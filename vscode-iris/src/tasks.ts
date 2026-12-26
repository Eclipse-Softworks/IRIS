import * as vscode from 'vscode';
import { buildGlobalFlags } from './commands';

/** Each provided task: its `iris` arguments and optional task group. */
const TASKS: Record<string, { args: string[]; group?: vscode.TaskGroup; useGlobalFlags?: boolean; background?: boolean }> = {
    // No group: VS Code's TaskGroup has only Clean, Build, Rebuild and Test,
    // so run/diagnostic tasks stay ungrouped.
    run: { args: ['run', '${file}'], useGlobalFlags: true },
    // Keeps going: runs, tests or checks the active file again on every save.
    watch: { args: ['watch', '${file}'], useGlobalFlags: true, background: true },
    'watch-test': { args: ['watch', '--test', '${file}'], useGlobalFlags: true, background: true },
    'watch-check': { args: ['watch', '--check', '${file}'], useGlobalFlags: true, background: true },
    build: { args: ['build', '${file}'], group: vscode.TaskGroup.Build, useGlobalFlags: true },
    // Native binary with DWARF debug info, for gdb/lldb or a preLaunchTask.
    'build-debug': { args: ['-g', 'build', '${file}'], group: vscode.TaskGroup.Build, useGlobalFlags: true },
    'build-gui': { args: ['build', '--gui', '${file}'], group: vscode.TaskGroup.Build, useGlobalFlags: true },
    bundle: { args: ['bundle', '--release'], group: vscode.TaskGroup.Build },
    'check-file': { args: ['check', '${file}'], group: vscode.TaskGroup.Test, useGlobalFlags: true },
    'test-file': { args: ['test', '${file}'], group: vscode.TaskGroup.Test, useGlobalFlags: true },
    check: { args: ['check'], group: vscode.TaskGroup.Test, useGlobalFlags: true },
    'check-strict': { args: ['--strict-ownership', '--strict-effects', 'check'], group: vscode.TaskGroup.Test, useGlobalFlags: true },
    test: { args: ['test'], group: vscode.TaskGroup.Test, useGlobalFlags: true },
    bench: { args: ['bench', '${file}'], useGlobalFlags: true },
    profile: { args: ['profile', '${file}'] },
    doctor: { args: ['doctor'] },
};

export class IrisTaskProvider implements vscode.TaskProvider {
    private readonly getIrisExe: () => string;

    constructor(getIrisExe: () => string) {
        this.getIrisExe = getIrisExe;
    }

    public provideTasks(): vscode.ProviderResult<vscode.Task[]> {
        return Object.keys(TASKS).map(name =>
            this.makeTask({ type: 'iris', task: name }, vscode.TaskScope.Workspace, name)!,
        );
    }

    public resolveTask(task: vscode.Task): vscode.Task | undefined {
        return this.makeTask(
            task.definition,
            task.scope ?? vscode.TaskScope.Workspace,
            task.name || task.definition.task,
        );
    }

    private makeTask(
        definition: vscode.TaskDefinition,
        scope: vscode.TaskScope | vscode.WorkspaceFolder,
        name: string,
    ): vscode.Task | undefined {
        const spec = TASKS[definition.task as string];
        if (!spec) {
            return undefined;
        }
        let args = spec.args;
        if (definition.task === 'test-file' && definition.testName) {
            args = [...args, '--exact', definition.testName];
        }
        if (definition.task === 'run' && Array.isArray(definition.args) && definition.args.length) {
            args = [...args, '--', ...definition.args.map(String)];
        }
        if (spec.useGlobalFlags) {
            const globalFlags = buildGlobalFlags(vscode.workspace.getConfiguration('iris'));
            // Never drop the value of a -D pair that happens to match a command name.
            const extraFlags = globalFlags.filter(flag =>
                !['--strict-effects', '--strict-ownership'].includes(flag) || !args.includes(flag));
            args = [...extraFlags, ...args];
        }
        const task = new vscode.Task(
            definition,
            scope,
            name,
            'iris',
            new vscode.ProcessExecution(this.getIrisExe(), args),
            spec.background ? '$iris-watch' : '$iris',
        );
        task.isBackground = !!spec.background;
        if (spec.group) {
            task.group = spec.group;
        }
        return task;
    }
}
