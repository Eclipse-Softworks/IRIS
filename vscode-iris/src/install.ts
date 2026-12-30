import * as vscode from 'vscode';
import { irisCompiler } from '../package.json';

/** The compiler this version of the extension is made for. */
export const COMPILER_TAG: string = `v${irisCompiler}`;
const RELEASES = 'https://github.com/Eclipse-Softworks/IRIS/releases/tag/' + COMPILER_TAG;
const SCRIPTS = `https://raw.githubusercontent.com/Eclipse-Softworks/IRIS/${COMPILER_TAG}/installer/`;

/**
 * What installs the compiler: the project's own script, of the same release as the compiler. It writes
 * to `~/.iris`, needs no administrator rights and compares the checksum of what it downloads. This
 * extension is there already, so the script leaves out its copy.
 */
export function installCommand(platform: NodeJS.Platform): { shell: string; args: string[]; script: string } {
    if (platform === 'win32') {
        const script = SCRIPTS + 'install.ps1';
        const command = `$ErrorActionPreference = 'Stop'; & ([scriptblock]::Create((irm ${script}))) -Version ${COMPILER_TAG} -NoVscode -Yes`;
        return { shell: 'powershell.exe', args: ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command', command], script };
    }
    const script = SCRIPTS + 'install.sh';
    const command = `set -o pipefail; curl -fsSL ${script} | bash -s -- --version ${COMPILER_TAG} --no-vscode --yes`;
    return { shell: 'bash', args: ['-c', command], script };
}

let installing: Promise<boolean> | undefined;

/** Asks, installs in a terminal, and says whether that worked. A second call joins the first. */
export function installCompiler(): Promise<boolean> {
    installing ??= ask().finally(() => { installing = undefined; });
    return installing;
}

async function ask(): Promise<boolean> {
    const { shell, args, script } = installCommand(process.platform);
    const answer = await vscode.window.showInformationMessage(
        `Install IRIS ${irisCompiler}?`,
        {
            modal: true,
            detail: 'This downloads the compiler and its tools, 100 to 700 MB depending on your system, '
                + 'from the IRIS releases on GitHub into the folder .iris in your home folder. It needs no '
                + 'administrator rights and adds that folder to your PATH.',
        },
        'Install', 'Look at the Script', 'Open the Release Page',
    );
    if (answer === 'Look at the Script') {
        void vscode.env.openExternal(vscode.Uri.parse(script));
        return false;
    }
    if (answer === 'Open the Release Page') {
        void vscode.env.openExternal(vscode.Uri.parse(RELEASES));
        return false;
    }
    if (answer !== 'Install') { return false; }

    const task = new vscode.Task(
        { type: 'process', task: 'install' }, vscode.TaskScope.Workspace, 'Install IRIS', 'IRIS',
        new vscode.ProcessExecution(shell, args),
    );
    task.presentationOptions = { reveal: vscode.TaskRevealKind.Always, focus: false, clear: true };
    const code = await runTask(task);
    if (code === 0) { return true; }
    const choice = await vscode.window.showErrorMessage(
        'IRIS was not installed. The terminal says why.', 'Try Again', 'Open the Release Page',
    );
    if (choice === 'Try Again') { return ask(); }
    if (choice) { void vscode.env.openExternal(vscode.Uri.parse(RELEASES)); }
    return false;
}

/** Runs `task` and gives its exit code, or `undefined` if it was closed before it ended. */
async function runTask(task: vscode.Task): Promise<number | undefined> {
    return new Promise((resolve, reject) => {
        let started: vscode.TaskExecution | undefined;
        const subscriptions = [
            vscode.tasks.onDidEndTaskProcess(e => { if (e.execution === started) { finish(e.exitCode); } }),
            vscode.tasks.onDidEndTask(e => { if (e.execution === started) { setTimeout(finish, 500); } }),
        ];
        const finish = (code?: number) => {
            subscriptions.forEach(s => s.dispose());
            resolve(code);
        };
        vscode.tasks.executeTask(task).then(execution => { started = execution; }, reject);
    });
}
