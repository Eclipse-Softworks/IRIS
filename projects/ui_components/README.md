# IRIS Component Lab

Run `iris run projects/ui_components/main.iris` from the IRIS repository root. For the packaged Windows build, extract the whole ZIP and run `ui_components.exe` beside `iris_ui_host.dll`.

## Try the five pages

* **Icons** — Search 192 vector icons by name. Try `panel left` or `panel_left`. Select a result, choose **Copy name**, or use the chevron to copy its SVG path. **Run preview** demonstrates a busy button. **Daylight** and **Midnight** switch the whole gallery theme.
* **Editors** — Edit the LaTeX field below the two editors for a live equation preview. Drag to select text. The toolbar can apply strikethrough, superscript or subscript and clear formatting. Use Ctrl+B, Ctrl+I and Ctrl+U in the rich text pane, and Ctrl+Z and Ctrl+Y in either pane. The code pane highlights IRIS keywords, numbers, comments and strings. Both documents live in memory. The sample named `main.iris` is safe to edit.
* **Data views** — Sort one million generated samples by clicking a column heading. Click again to reverse the order. Use the wheel or the paging buttons, and expand folders in the browser. Drag **Drag to dock** to an edge or choose an edge on the toolbar. Drag the divider to resize the pane. After **Hide**, choose any edge to restore it.
* **Pickers** — Change the calendar month, year and day, adjust the 24-hour clock, or adjust the red, green, blue and alpha channels. The banner reports all three values, including the color as `#RRGGBBAA`.
* **Designer** — Click a palette tool to insert it or drag it onto the canvas. Drag a control to move it or drag its lower-right handle to resize. Escape cancels a drag. Edit the caption, duplicate or delete a selection, undo or redo changes, toggle snapping and switch to **Preview**.

**Save JSON** overwrites `studio-design.json` in the process working directory. **Load JSON** reads that file. **Export IRIS** overwrites `studio-view.iris` there. Run `iris run studio-view.iris` from that directory to open the generated layout. Add your own application state and action handlers to give the controls behavior. The designer stores fixed positions and sizes for eight widget kinds.

## Use the components in your app

Import `std.ui_studio` for the complete set. [workbench.iris](workbench.iris) shows how to retain state between frames, build the tree and route each event after `ui_apply_event`.

| Task | API and state |
| --- | --- |
| Preview math and styled text | Call `ui_latex` on the current input value. The panel also uses `ui_markdown` and `ui_rich_text`. See the [formatting reference](../../docs/stdlib-reference.md#ui-text-formatting). |
| Edit a document | Create `ui_document(text, code)` once. Pass it to `ui_editor` and `ui_editor_toolbar` with the same key. Route toolbar actions through `ui_editor_action`. Read `ui_revision(doc).text` and formatting marks. |
| Display a large data set | Keep a `UiViewport` and update it with `ui_view_event` and `ui_view_action`. Supply a row callback to `ui_data_grid` that maps each requested view index to cells using the current sort column and direction. Only visible rows are requested. |
| Display a hierarchy | Build a preorder list of `UiBranch` values and call `ui_outline`. Pass the index to `ui_tree_view` and rebuild it on expansion with `ui_outline_toggle`. Both views use fixed-height rows. |
| Arrange panels | Use `ui_toolbar` for actions and `ui_dock_panel` for an edge split. Apply `ui_dock_drop` on pointer release and lay out with `ui_layout_with_state` to retain divider positions. |
| Edit values | Pair `ui_date_picker`, `ui_time_picker` and `ui_color_picker` with `ui_date_action`, `ui_time_update` and `ui_color_update`. |
| Design a view | Give `ui_design_palette`, `ui_design_canvas` and `ui_design_event` a shared key. Persist with `ui_design_json` and `ui_design_load`. Generate source with `ui_design_source`. |

See the [widget guide](../../docs/BOOK.md#configurable-buttons-and-status-banners) for button variants and icons.

## Verify and package

From this directory run `iris test main.iris` and `iris bundle . --format zip --release`. The executable accepts `--page icons|editors|data|pickers|designer`. To render an image without opening a window, run `ui_components.exe --light --page designer --headless-snapshot preview.png`. Omit `--light` for the dark theme.
