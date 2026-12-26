import * as vscode from 'vscode';
import { discoverFunctions } from './discovery';

export class IrisCodeLensProvider implements vscode.CodeLensProvider {
    private readonly changed = new vscode.EventEmitter<void>();
    readonly onDidChangeCodeLenses = this.changed.event;

    refresh(): void { this.changed.fire(); }
    dispose(): void { this.changed.dispose(); }

    provideCodeLenses(document: vscode.TextDocument): vscode.CodeLens[] {
        const config = vscode.workspace.getConfiguration('iris', document.uri);
        if (!config.get('codeLens.enabled', true)) { return []; }
        const lenses: vscode.CodeLens[] = [];
        for (const fn of discoverFunctions(document.getText())) {
            const range = new vscode.Range(fn.line, fn.column, fn.line, fn.column + fn.name.length);
            const add = (title: string, command: string, tooltip: string) =>
                lenses.push(new vscode.CodeLens(range, { title, command, arguments: [document.uri, fn.name], tooltip }));
            if (fn.isTest) {
                add('$(beaker) Run Test', 'iris.runTest', `Run ${fn.name}()`);
                add('$(debug-alt) Debug Test', 'iris.debugTest', `Stop at entry to ${fn.name}()`);
            } else if (fn.name === 'main') {
                add('$(play) Run File', 'iris.runFile', 'Run this IRIS program');
                add('$(debug-alt) Debug File', 'iris.debugFile', 'Debug this IRIS program');
            } else if (config.get('codeLens.functions', true)) {
                add('$(debug-alt) Debug Function', 'iris.debugFunction', `Trace ${fn.name}() from its first line`);
            }
        }
        return lenses;
    }
}
