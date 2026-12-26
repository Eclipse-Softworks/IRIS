use std::collections::{HashMap, HashSet};

use accesskit::{Node, NodeId, Rect, Role, Tree, TreeUpdate};

use crate::protocol::A11yCommand;

/// The latest complete tree for a native window, even while its adapter is inactive.
pub(crate) struct A11ySnapshot {
    fingerprint: Option<u64>,
    update: TreeUpdate,
}

impl A11ySnapshot {
    pub(crate) fn new(title: &str) -> Self {
        Self {
            fingerprint: None,
            update: A11yTreeState::default().build_tree_update(title),
        }
    }

    pub(crate) fn capture(&mut self, frame: &A11yTreeState, title: &str) -> bool {
        let fingerprint = frame.fingerprint();
        if self.fingerprint == Some(fingerprint) {
            return false;
        }
        self.update = frame.build_tree_update(title);
        self.fingerprint = Some(fingerprint);
        true
    }

    pub(crate) fn set_title(&mut self, title: &str) {
        self.update.nodes[0].1.set_label(title);
    }

    pub(crate) fn tree_update(&self) -> TreeUpdate {
        self.update.clone()
    }
}

#[derive(Debug, Default)]
pub struct A11yTreeState {
    commands: Vec<A11yCommand>,
}

impl A11yTreeState {
    pub fn begin_frame(&mut self) {
        self.commands.clear();
    }

    pub fn push_node(&mut self, cmd: &A11yCommand) {
        self.commands.push(cmd.clone());
    }

    pub fn node_count(&self) -> usize {
        self.commands.len()
    }

    pub fn commands(&self) -> &[A11yCommand] {
        &self.commands
    }

    /// Cheap order-sensitive fingerprint of the whole command list, so the
    /// host can skip rebuilding and re-emitting an identical AccessKit tree
    /// every frame just because a frame was presented.
    pub fn fingerprint(&self) -> u64 {
        const OFFSET: u64 = 0xcbf29ce484222325;
        const PRIME: u64 = 0x00000100000001b3;
        fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
            for &b in bytes {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(PRIME);
            }
            hash
        }
        let mut h = OFFSET;
        h = mix(h, &(self.commands.len() as u64).to_le_bytes());
        for cmd in &self.commands {
            for v in [cmd.node_id, cmd.parent_id, cmd.role as u64] {
                h = mix(h, &v.to_le_bytes());
            }
            for v in [cmd.x, cmd.y, cmd.w, cmd.h] {
                h = mix(h, &v.to_bits().to_le_bytes());
            }
            h = mix(h, &(cmd.state_flags as u64).to_le_bytes());
            h = mix(h, &(cmd.label.len() as u64).to_le_bytes());
            h = mix(h, cmd.label.as_bytes());
        }
        h
    }

    pub fn build_tree_update(&self, title: &str) -> TreeUpdate {
        let root_id = NodeId(0);
        let mut root_node = Node::new(Role::Window);
        root_node.set_label(title.to_owned());

        let mut used_ids = HashSet::new();
        let commands: Vec<_> = self
            .commands
            .iter()
            .filter(|cmd| used_ids.insert(cmd.node_id.max(1)))
            .collect();
        let mut parents: HashMap<_, _> = commands
            .iter()
            .map(|cmd| {
                let parent = if used_ids.contains(&cmd.parent_id) {
                    cmd.parent_id
                } else {
                    0
                };
                (cmd.node_id.max(1), parent)
            })
            .collect();

        // Every node must reach the synthetic root. Break a cycle by attaching
        // the first repeated node to the root, preserving the other edges.
        let mut resolved = HashSet::from([0]);
        let mut visiting = HashSet::new();
        for cmd in &commands {
            let mut id = cmd.node_id.max(1);
            while !resolved.contains(&id) {
                if !visiting.insert(id) {
                    parents.insert(id, 0);
                    break;
                }
                id = parents[&id];
            }
            resolved.extend(visiting.drain());
        }

        let mut children_map: HashMap<u64, Vec<NodeId>> = HashMap::new();
        for cmd in &commands {
            let id = cmd.node_id.max(1);
            children_map
                .entry(parents[&id])
                .or_default()
                .push(NodeId(id));
        }
        root_node.set_children(children_map.remove(&0).unwrap_or_default());

        let mut focused: Option<NodeId> = None;
        let mut nodes: Vec<(NodeId, Node)> = Vec::with_capacity(commands.len() + 1);
        nodes.push((root_id, root_node));

        for cmd in commands {
            let raw_id = cmd.node_id.max(1);
            let nid = NodeId(raw_id);
            let role = map_role(cmd.role);
            let mut b = Node::new(role);
            if !cmd.label.is_empty() {
                if role == Role::Label {
                    b.set_value(cmd.label.clone());
                } else {
                    b.set_label(cmd.label.clone());
                }
            }
            if [cmd.x, cmd.y, cmd.w, cmd.h].into_iter().all(f32::is_finite) {
                let x = f64::from(cmd.x);
                let y = f64::from(cmd.y);
                b.set_bounds(Rect::new(
                    x,
                    y,
                    x + f64::from(cmd.w.max(0.0)),
                    y + f64::from(cmd.h.max(0.0)),
                ));
            }
            let disabled = cmd.state_flags & 1 != 0;
            if disabled {
                b.set_disabled();
            }
            if (cmd.state_flags & 2) != 0 {
                b.set_toggled(accesskit::Toggled::True);
            } else if matches!(role, Role::CheckBox | Role::Switch) {
                b.set_toggled(accesskit::Toggled::False);
            }
            if !disabled && (cmd.state_flags & 4) != 0 {
                focused = Some(nid);
            }
            if let Some(ch) = children_map.remove(&raw_id) {
                b.set_children(ch);
            }
            nodes.push((nid, b));
        }

        TreeUpdate {
            nodes,
            tree: Some(Tree::new(root_id)),
            focus: focused.unwrap_or(root_id),
        }
    }
}

fn map_role(role: i32) -> Role {
    match role {
        1 => Role::Window,
        2 => Role::Label,
        3 => Role::Button,
        4 => Role::TextInput,
        5 => Role::CheckBox,
        6 => Role::Switch,
        7 => Role::Slider,
        8 => Role::List,
        9 => Role::ListItem,
        10 => Role::Canvas,
        _ => Role::GenericContainer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use accesskit::Toggled;

    fn command(node_id: u64, parent_id: u64, role: i32, state_flags: i32) -> A11yCommand {
        A11yCommand {
            node_id,
            parent_id,
            role,
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 24.0,
            state_flags,
            label: format!("Control {node_id}"),
        }
    }

    #[test]
    fn retained_tree_handles_late_activation_rename_and_empty_frames() {
        let mut primary = A11ySnapshot::new("Primary");
        let secondary = A11ySnapshot::new("Secondary");
        let mut frame = A11yTreeState::default();
        frame.push_node(&command(1, 0, 3, 4));

        assert!(primary.capture(&frame, "Primary"));
        assert!(!primary.capture(&frame, "Primary"));
        let update = primary.tree_update();
        assert_eq!(update.focus, NodeId(1));
        assert_eq!(update.nodes[0].1.children(), &[NodeId(1)]);
        assert_eq!(
            secondary.tree_update().nodes[0].1.label(),
            Some("Secondary")
        );
        assert!(secondary.tree_update().nodes[0].1.children().is_empty());

        primary.set_title("Renamed");
        assert!(!primary.capture(&frame, "Renamed"));
        assert_eq!(primary.tree_update().nodes[0].1.label(), Some("Renamed"));
        assert_eq!(primary.tree_update().focus, NodeId(1));

        frame.begin_frame();
        assert!(primary.capture(&frame, "Renamed"));
        let update = primary.tree_update();
        assert_eq!(update.focus, NodeId(0));
        assert_eq!(update.nodes.len(), 1);
        assert!(update.nodes[0].1.children().is_empty());
        assert!(!primary.capture(&frame, "Renamed"));
    }

    #[test]
    fn tree_keeps_valid_links_and_recovers_invalid_links_and_duplicates() {
        let mut frame = A11yTreeState::default();
        frame.push_node(&command(2, 1, 5, 4));
        frame.push_node(&command(1, 0, 8, 0));
        frame.push_node(&command(2, 0, 3, 0));
        frame.push_node(&command(3, 99, 6, 1 | 2 | 4));
        frame.push_node(&command(4, 5, 3, 0));
        frame.push_node(&command(5, 4, 3, 0));
        frame.push_node(&command(6, 6, 3, 0));
        let mut invalid_bounds = command(7, 0, 3, 0);
        invalid_bounds.x = f32::NAN;
        frame.push_node(&invalid_bounds);

        let update = frame.build_tree_update("Test");
        let nodes: HashMap<_, _> = update.nodes.iter().map(|(id, node)| (*id, node)).collect();
        assert_eq!(update.nodes.len(), 8);
        assert_eq!(update.focus, NodeId(2));
        assert_eq!(
            nodes[&NodeId(0)].children(),
            &[NodeId(1), NodeId(3), NodeId(4), NodeId(6), NodeId(7)]
        );
        assert_eq!(nodes[&NodeId(1)].children(), &[NodeId(2)]);
        assert_eq!(nodes[&NodeId(4)].children(), &[NodeId(5)]);
        assert_eq!(nodes[&NodeId(2)].role(), Role::CheckBox);
        assert_eq!(nodes[&NodeId(2)].toggled(), Some(Toggled::False));
        assert!(nodes[&NodeId(3)].is_disabled());
        assert_eq!(nodes[&NodeId(3)].toggled(), Some(Toggled::True));
        assert!(nodes[&NodeId(7)].bounds().is_none());
    }
}
