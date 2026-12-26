import * as vscode from 'vscode';
import * as fs from 'fs';
import { isWorkspaceBuild, allWorkspaceBuilds, probeIrisExe } from './irisExe';

let statusBar: vscode.StatusBarItem;
let cachedVersionInfo: IrisVersionInfo | null = null;

export interface IrisVersionInfo {
    version: string | null;
    gitCommit: string | null;
    gitBranch: string | null;
    buildDate: string | null;
    target: string | null;
    rustc: string | null;
    fullOutput: string | null;
}

export function initStatusBar(context: vscode.ExtensionContext): vscode.StatusBarItem {
    statusBar = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 10);
    statusBar.command = 'iris.serverMenu';
    statusBar.tooltip = 'IRIS Language Server — Click for options';
    context.subscriptions.push(statusBar);
    updateStatusBar('starting');
    statusBar.show();
    return statusBar;
}

export function getIrisVersionInfo(executablePathFinder: () => string): IrisVersionInfo {
    if (cachedVersionInfo) { return cachedVersionInfo; }
    try {
        const exe = executablePathFinder();
        const probe = probeIrisExe(exe);
        const out = probe.fullOutput;
        if (!probe.ok || !out) {
            return { version: null, gitCommit: null, gitBranch: null, buildDate: null, target: null, rustc: null, fullOutput: null };
        }

        const versionMatch = out.match(/iris\s+(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)/);
        const commitMatch = out.match(/Git commit:\s*([0-9a-f]{7,40})/);
        const branchMatch = out.match(/Git branch:\s*(\S+)/);
        const dateMatch = out.match(/Build date:\s*(\S+)/);
        const targetMatch = out.match(/Target:\s*(\S+)/);
        const rustcMatch = out.match(/Built with:\s*(.+)/);

        cachedVersionInfo = {
            version: versionMatch ? versionMatch[1] : null,
            gitCommit: commitMatch ? commitMatch[1].substring(0, 9) : null,
            gitBranch: branchMatch ? branchMatch[1] : null,
            buildDate: dateMatch ? dateMatch[1] : null,
            target: targetMatch ? targetMatch[1] : null,
            rustc: rustcMatch ? rustcMatch[1].trim() : null,
            fullOutput: out,
        };
        return cachedVersionInfo;
    } catch {
        return { version: null, gitCommit: null, gitBranch: null, buildDate: null, target: null, rustc: null, fullOutput: null };
    }
}

export function clearVersionCache(): void {
    cachedVersionInfo = null;
}

export function updateStatusBar(state: 'starting' | 'running' | 'stopped' | 'error', executablePathFinder?: () => string): void {
    if (!statusBar) { return; }
    const icons: Record<string, string> = {
        starting: '$(loading~spin)',
        running:  '$(check)',
        stopped:  '$(circle-outline)',
        error:    '$(error)',
    };
    const colors: Record<string, vscode.ThemeColor | undefined> = {
        starting: undefined,
        running:  undefined,
        stopped:  new vscode.ThemeColor('statusBarItem.warningBackground'),
        error:    new vscode.ThemeColor('statusBarItem.errorBackground'),
    };
    const info = executablePathFinder ? getIrisVersionInfo(executablePathFinder) : { version: null, gitCommit: null, gitBranch: null, buildDate: null, target: null, rustc: null };
    const label = info.version ? `IRIS v${info.version}` : 'IRIS';
    statusBar.text = `${icons[state]} ${label}`;
    statusBar.backgroundColor = colors[state];

    const parts: string[] = [`IRIS Language Server: ${state}`];
    // The editor's diagnostics come from this compiler. If the workspace
    // holds a newer build, they can disagree with what `iris` reports in the
    // terminal -- errors for code that compiles, or none for code that does
    // not. Say so where it is seen.
    const stale = executablePathFinder ? newerWorkspaceBuild(executablePathFinder()) : undefined;
    if (stale && state === 'running') {
        statusBar.text = `$(warning) ${label} (older than workspace build)`;
        statusBar.backgroundColor = new vscode.ThemeColor('statusBarItem.warningBackground');
        parts.push(`Diagnostics may not match: ${stale} is newer than the compiler in use. Remove iris.executablePath, or point it at that build.`);
    }
    if (info.version) { parts.push(`Version: ${info.version}`); }
    if (info.gitCommit) { parts.push(`Commit: ${info.gitCommit}`); }
    if (info.gitBranch) { parts.push(`Branch: ${info.gitBranch}`); }
    if (info.buildDate) { parts.push(`Built: ${info.buildDate}`); }
    if (info.target) { parts.push(`Target: ${info.target}`); }
    if (info.rustc) { parts.push(`Rustc: ${info.rustc}`); }
    if (executablePathFinder) { parts.push('Compiler  ' + executablePathFinder()); }
    parts.push('Click for server options');
    statusBar.tooltip = parts.join('\n');
}

/** A workspace build newer than `exe`, when `exe` is not itself one. */
function newerWorkspaceBuild(exe: string): string | undefined {
    if (isWorkspaceBuild(exe)) { return undefined; }
    let exeTime: number;
    try { exeTime = fs.statSync(exe).mtimeMs; } catch { return undefined; }
    for (const build of allWorkspaceBuilds()) {
        try {
            const st = fs.statSync(build);
            if (st.isFile() && st.mtimeMs > exeTime) { return build; }
        } catch { /* not built */ }
    }
    return undefined;
}

export async function showServerMenu(
    context: vscode.ExtensionContext,
    isLspRunning: boolean,
    actions: {
        restartLsp: () => Promise<void>;
        stopLsp: () => Promise<void>;
        startLsp: () => Promise<void>;
        showServerOutput: () => void;
        openRepl: () => void;
        showFullVersion: () => void;
    }
): Promise<void> {
    const items: vscode.QuickPickItem[] = [
        { label: '$(debug-restart) Restart Language Server', description: 'Restart the IRIS LSP server' },
        { label: isLspRunning ? '$(debug-stop) Stop Language Server' : '$(play) Start Language Server',
          description: isLspRunning ? 'Stop the IRIS LSP server' : 'Start the IRIS LSP server' },
        { label: '$(search) Select / Auto-Detect Compiler...', description: 'Choose or auto-detect the iris executable path' },
        { label: '$(output) Show Server Output', description: 'Open the language server output channel' },
        { label: '$(terminal) Open REPL', description: 'Open an interactive IRIS session' },
        { label: '$(check-all) Check Project', description: 'Run static type, borrow, and effect checks across workspace' },
        { label: '$(heart) Run Toolchain Doctor', description: 'Verify compiler, LLVM-C, linker, debugger, and optional stacks' },
        { label: '$(tools) Set Up Toolchain...', description: 'Install the linker, UI, machine learning or WebAssembly parts' },
        { label: '$(cloud-download) Check for Updates', description: 'Ask whether a newer IRIS compiler exists' },
        { label: '$(info) Show Version Info', description: 'Display full IRIS compiler version information' },
        { label: '$(gear) Open Settings', description: 'Configure IRIS extension settings' },
    ];

    const pick = await vscode.window.showQuickPick(items, { placeHolder: 'IRIS Language Server' });
    if (!pick) { return; }

    if (pick.label.includes('Restart')) {
        await actions.restartLsp();
    } else if (pick.label.includes('Stop')) {
        await actions.stopLsp();
    } else if (pick.label.includes('Start')) {
        await actions.startLsp();
    } else if (pick.label.includes('Select / Auto-Detect')) {
        await vscode.commands.executeCommand('iris.selectExecutable');
    } else if (pick.label.includes('Output')) {
        actions.showServerOutput();
    } else if (pick.label.includes('REPL')) {
        actions.openRepl();
    } else if (pick.label.includes('Check Project')) {
        vscode.commands.executeCommand('iris.checkWorkspace');
    } else if (pick.label.includes('Set Up')) {
        vscode.commands.executeCommand('iris.setup');
    } else if (pick.label.includes('Updates')) {
        vscode.commands.executeCommand('iris.checkForUpdates');
    } else if (pick.label.includes('Doctor')) {
        vscode.commands.executeCommand('iris.doctor');
    } else if (pick.label.includes('Version')) {
        actions.showFullVersion();
    } else if (pick.label.includes('Settings')) {
        vscode.commands.executeCommand('workbench.action.openSettings', 'iris');
    }
}
