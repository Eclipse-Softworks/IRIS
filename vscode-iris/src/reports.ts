import * as vscode from 'vscode';
import * as child_process from 'child_process';
import * as fs from 'fs/promises';
import * as os from 'os';
import * as path from 'path';
import { buildGlobalFlags } from './commands';
import { publishProblems } from './problems';
import { endTree } from './runner';
import { FileTarget, savedIrisFile } from './targets';

interface Result { code: number | null; stdout: string; stderr: string; cancelled: boolean }

/** Runs a program behind a progress message that can cancel it. */
function capture(title: string, exe: string, args: string[], cwd: string, env?: NodeJS.ProcessEnv): Thenable<Result> {
    return vscode.window.withProgress({
        location: vscode.ProgressLocation.Notification, title, cancellable: true,
    }, (_progress, token) => new Promise<Result>(resolve => {
        const proc = child_process.spawn(exe, args, {
            shell: false, windowsHide: true, cwd, env: { ...process.env, ...env }, stdio: ['ignore', 'pipe', 'pipe'],
            detached: process.platform !== 'win32',
        });
        const result: Result = { code: null, stdout: '', stderr: '', cancelled: false };
        const cancel = token.onCancellationRequested(() => { result.cancelled = true; endTree(proc); });
        proc.stdout.setEncoding('utf8').on('data', (data: string) => { result.stdout += data; });
        proc.stderr.setEncoding('utf8').on('data', (data: string) => { result.stderr += data; });
        proc.on('error', err => { result.stderr += err.message; });
        proc.on('close', code => { cancel.dispose(); resolve({ ...result, code }); });
    }));
}

function failed(result: Result, what: string, file: string, output: vscode.OutputChannel): boolean {
    if (result.cancelled) { return true; }
    if (result.code === 0) { return false; }
    output.appendLine(what + ' failed');
    output.appendLine(result.stderr || result.stdout);
    output.show(true);
    publishProblems(result.stderr, file);
    return true;
}

/** A page made by the compiler. It may not run scripts or load anything. */
export function reportPage(body: string): string {
    const policy = "default-src 'none'; img-src data:; style-src 'unsafe-inline'";
    const meta = `<meta http-equiv="Content-Security-Policy" content="${policy}">`;
    return /<head>/i.test(body) ? body.replace(/<head>/i, found => found + meta)
        : `<!DOCTYPE html><html><head>${meta}<style>body { background: #fff; margin: 8px } svg { max-width: 100%; height: auto }</style></head><body>${body}</body></html>`;
}

function showPage(kind: string, title: string, body: string): void {
    const panel = vscode.window.createWebviewPanel(kind, title, { viewColumn: vscode.ViewColumn.Beside, preserveFocus: true }, {
        enableScripts: false, localResourceRoots: [], enableFindWidget: true,
    });
    panel.webview.html = reportPage(body);
}

/** Runs the program in the interpreter, then shows where the time went as a table and a flame graph. */
export async function profile(target: FileTarget, getIrisExe: () => string, output: vscode.OutputChannel): Promise<void> {
    const uri = await savedIrisFile(target);
    if (!uri) { return; }
    const file = uri.fsPath;
    const name = path.basename(file);
    const folder = await fs.mkdtemp(path.join(os.tmpdir(), 'iris-profile-'));
    try {
        const svg = path.join(folder, 'flame.svg');
        const flags = buildGlobalFlags(vscode.workspace.getConfiguration('iris', uri));
        const result = await capture('IRIS — Profiling ' + name, getIrisExe(), [...flags, 'profile', '--svg', svg, file], path.dirname(file));
        if (failed(result, 'iris profile', file, output)) { return; }
        output.clear();
        output.appendLine(result.stderr.replace(/^wrote flame graph: .*\r?\n/m, '') + (result.stdout && '\nOutput of the program\n' + result.stdout));
        output.show(true);
        showPage('iris.profile', 'Profile — ' + name, await fs.readFile(svg, 'utf8'));
    } finally {
        await fs.rm(folder, { recursive: true, force: true });
    }
}

/** Shows the documentation made from the file's `///` comments. */
export async function showDocs(target: FileTarget, getIrisExe: () => string, output: vscode.OutputChannel): Promise<void> {
    const uri = await savedIrisFile(target);
    if (!uri) { return; }
    const name = path.basename(uri.fsPath);
    const result = await capture('IRIS — Documentation for ' + name, getIrisExe(), ['docs', uri.fsPath], path.dirname(uri.fsPath));
    if (failed(result, 'iris docs', uri.fsPath, output)) { return; }
    showPage('iris.docs', 'Docs — ' + name, result.stdout);
    const save = await vscode.window.showInformationMessage('Documentation for ' + name + ' is ready.', 'Save as HTML');
    if (save) {
        const to = await vscode.window.showSaveDialog({
            defaultUri: vscode.Uri.file(uri.fsPath.replace(/\.iris$/, '.html')), filters: { HTML: ['html'] },
        });
        if (to) { await vscode.workspace.fs.writeFile(to, Buffer.from(result.stdout, 'utf8')); }
    }
}

/** Builds the program, runs it once to count what it does most, and builds it again for that. */
export async function buildWithProfile(target: FileTarget, getIrisExe: () => string, output: vscode.OutputChannel): Promise<void> {
    const uri = await savedIrisFile(target);
    if (!uri) { return; }
    const file = uri.fsPath;
    const name = path.basename(file, '.iris');
    const cwd = path.dirname(file);
    const suffix = process.platform === 'win32' ? '.exe' : '';
    const flags = buildGlobalFlags(vscode.workspace.getConfiguration('iris', uri));
    const exe = getIrisExe();
    const folder = await fs.mkdtemp(path.join(os.tmpdir(), 'iris-pgo-'));
    try {
        const trial = path.join(folder, name + suffix);
        const counts = path.join(folder, 'iris.profile');
        const built = path.join(cwd, name + suffix);
        const steps: [string, string, string[]][] = [
            ['1 of 3: building ' + name + ' with counters', exe, [...flags, '--pgo-generate', 'build', '-o', trial, file]],
            ['2 of 3: ' + name + ' is running. Use it as usual, then close it', trial, []],
            ['3 of 3: building ' + name + ' for that use', exe, [...flags, '--pgo-use', counts, 'build', '-o', built, file]],
        ];
        for (const [title, program, args] of steps) {
            const result = await capture('IRIS — ' + title, program, args, cwd, { IRIS_PROFILE_FILE: counts });
            if (failed(result, 'Step ' + title, file, output)) { return; }
        }
        void vscode.window.showInformationMessage('IRIS built ' + built + ' from the recorded run.');
    } finally {
        await fs.rm(folder, { recursive: true, force: true });
    }
}
