import * as vscode from 'vscode';
import * as child_process from 'child_process';
import * as path from 'path';
import { buildRunArgs, configuredArgs, splitArgs } from './commands';
import { publishProblems, runDiagCollection } from './problems';
import { FileTarget, savedIrisFile } from './targets';

/** Ends a program and what it started. Older compilers leave the program running when only `iris run` ends. */
export function endTree(proc: child_process.ChildProcess): void {
    if (proc.pid === undefined || proc.exitCode !== null || proc.signalCode !== null) { return; }
    if (process.platform === 'win32') {
        child_process.execFile('taskkill', ['/pid', String(proc.pid), '/T', '/F'], { windowsHide: true }, () => { proc.kill(); });
    } else {
        try { process.kill(-proc.pid, 'SIGTERM'); } catch { proc.kill(); }
    }
}

/** Runs one program at a time: starting one ends the one before, like a restart. */
export class ProgramRunner implements vscode.Disposable {
    private current: { proc: child_process.ChildProcess; closed: Promise<void>; stopped: boolean } | undefined;
    private readonly item = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 9);
    /** The last arguments typed for each file. */
    private readonly typed = new Map<string, string>();

    constructor(private readonly getIrisExe: () => string, private readonly output: vscode.OutputChannel) {
        this.item.command = 'iris.stop';
    }

    dispose(): void {
        if (this.current) { endTree(this.current.proc); }
        this.item.dispose();
    }

    async stop(): Promise<void> {
        const run = this.current;
        if (!run) { return; }
        run.stopped = true;
        endTree(run.proc);
        await run.closed;
    }

    /** Asks for the arguments, starting from the last ones, and runs with them. */
    async runWithArgs(target: FileTarget): Promise<void> {
        const uri = await savedIrisFile(target);
        if (!uri) { return; }
        const line = await vscode.window.showInputBox({
            title: 'IRIS — Run ' + path.basename(uri.fsPath) + ' with Arguments',
            prompt: 'Arguments for the program. Put quotes around one that contains spaces. Set iris.run.args to use some every time.',
            value: this.typed.get(uri.fsPath) ?? '',
            placeHolder: '--camera 0 "a file.txt"',
        });
        if (line === undefined) { return; }
        this.typed.set(uri.fsPath, line);
        await this.run(uri, splitArgs(line));
    }

    async run(target: FileTarget, programArgs?: string[]): Promise<void> {
        const uri = await savedIrisFile(target);
        if (!uri) { return; }
        await this.stop();
        const file = uri.fsPath;
        const name = path.basename(file);
        const cfg = vscode.workspace.getConfiguration('iris', uri);
        const args = buildRunArgs(file, 'run', cfg, undefined, programArgs ?? configuredArgs(cfg));
        const exe = this.getIrisExe();
        const { output } = this;
        runDiagCollection.clear();
        output.clear();
        output.show(true);
        output.appendLine('$ iris ' + args.slice(args.indexOf('run')).map(a => a === file ? name : a).join(' ') + '\n');
        const began = Date.now();
        const proc = child_process.spawn(exe, args, {
            shell: false, windowsHide: true, cwd: path.dirname(file), stdio: ['ignore', 'pipe', 'pipe'],
            detached: process.platform !== 'win32',
        });
        let stderr = '';
        let failedToStart = false;
        const closed = new Promise<void>(resolve => {
            proc.stdout.setEncoding('utf8').on('data', (data: string) => output.append(data));
            proc.stderr.setEncoding('utf8').on('data', (data: string) => { stderr += data; output.append(data); });
            proc.on('error', err => {
                failedToStart = true;
                output.appendLine(err.message);
                void vscode.window.showErrorMessage('IRIS could not launch ' + exe, 'Select Compiler')
                    .then(action => { if (action) { void vscode.commands.executeCommand('iris.selectExecutable'); } });
            });
            proc.on('close', () => resolve());
        });
        const run = { proc, closed, stopped: false };
        this.current = run;
        this.item.text = '$(debug-stop) ' + name;
        this.item.tooltip = 'Stop ' + name;
        this.item.show();
        void vscode.commands.executeCommand('setContext', 'iris.running', true);
        await closed;
        if (this.current === run) {
            this.current = undefined;
            this.item.hide();
            void vscode.commands.executeCommand('setContext', 'iris.running', false);
        }
        const time = cfg.get('showTimingOnRun', true) ? ' after ' + (Date.now() - began) + ' ms' : '';
        if (run.stopped) { output.appendLine('\nStopped' + time); return; }
        if (failedToStart) { return; }
        publishProblems(stderr, file);
        const code = proc.exitCode;
        output.appendLine('\n' + (code === 0 ? '✓ Done' : '✗ Failed') + ' (exit ' + code + ')' + time);
        if (code !== 0) {
            void vscode.window.showErrorMessage('iris run ' + name + ' failed', 'Show Problems', 'Show Output').then(action => {
                if (action === 'Show Problems') { void vscode.commands.executeCommand('workbench.actions.view.problems'); }
                if (action === 'Show Output') { output.show(); }
            });
        }
    }
}
