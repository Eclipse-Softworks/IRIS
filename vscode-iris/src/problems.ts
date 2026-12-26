import * as path from 'path';
import * as vscode from 'vscode';

export const runDiagCollection = vscode.languages.createDiagnosticCollection('iris-run');

export interface Problem {
    file: string;
    code?: string;
    message: string;
    severity: 'error' | 'warning';
    line: number;
    column: number;
    endLine: number;
    endColumn: number;
}

function sourceFile(file: string | undefined, main: string): string {
    return file && !file.startsWith('<') ? path.resolve(path.dirname(main), file) : main;
}

/** Accept both human diagnostics and the CLI's one-object-per-line format. */
export function parseProblems(stderr: string, main: string): Problem[] {
    const lines = stderr.replace(/\x1b\[[0-9;]*m/g, '').split(/\r?\n/);
    const results: Problem[] = [];
    for (let i = 0; i < lines.length; i++) {
        const text = lines[i];
        if (text.startsWith('{')) {
            try {
                const diagnostic = JSON.parse(text);
                const span = diagnostic.spans?.find((s: { is_primary: boolean }) => s.is_primary);
                if (span && typeof diagnostic.message === 'string') {
                    results.push({
                        file: sourceFile(span.file_name, main),
                        message: diagnostic.message, code: diagnostic.code,
                        severity: diagnostic.level === 'warning' ? 'warning' : 'error',
                        line: span.line_start, column: span.column_start,
                        endLine: span.line_end, endColumn: span.column_end,
                    });
                }
            } catch { /* A program can also write arbitrary text to stderr. */ }
            continue;
        }
        const match = /^\s*(error|warning)(?:\[(\w+)\])?\s*:\s*(.+)/i.exec(text);
        if (!match) { continue; }
        // Match the last two colon-separated numbers, preserving drive letters.
        const loc = /^\s*-->\s*(.+):(\d+):(\d+)\s*$/.exec(lines[i + 1] ?? '');
        const line = Number(loc?.[2] ?? /line (\d+)/i.exec(match[3])?.[1] ?? 1);
        const column = Number(loc?.[3] ?? 1);
        const width = loc && /^\s*\|\s*(\^+)/.exec(lines[i + 4] ?? '')?.[1].length;
        results.push({
            file: sourceFile(loc?.[1], main), code: match[2], message: match[3].trim(),
            severity: match[1].toLowerCase() === 'warning' ? 'warning' : 'error',
            line, column, endLine: line, endColumn: column + (width || 1),
        });
    }
    return results;
}

export function publishProblems(stderr: string, main: string): void {
    const grouped = new Map<string, vscode.Diagnostic[]>();
    for (const problem of parseProblems(stderr, main)) {
        const { file, line, column, endLine, endColumn } = problem;
        if (![line, column, endLine, endColumn].every(n => Number.isSafeInteger(n) && n > 0)) { continue; }
        const range = new vscode.Range(line - 1, column - 1, endLine - 1, endColumn - 1);
        const diag = new vscode.Diagnostic(range, problem.message, problem.severity === 'warning'
            ? vscode.DiagnosticSeverity.Warning : vscode.DiagnosticSeverity.Error);
        diag.source = 'iris';
        diag.code = problem.code;
        const list = grouped.get(file) ?? [];
        list.push(diag);
        grouped.set(file, list);
    }
    runDiagCollection.clear();
    for (const [file, diagnostics] of grouped) {
        runDiagCollection.set(vscode.Uri.file(file), diagnostics);
    }
}

export const explainActions: vscode.CodeActionProvider = {
    provideCodeActions(_document, _range, context) {
        const codes = new Set<string>();
        for (const diag of context.diagnostics) {
            const code = typeof diag.code === 'object' ? diag.code.value : diag.code;
            if (typeof code === 'string' && /^E\d{4}$/.test(code) && (!diag.source || /iris/i.test(diag.source))) {
                codes.add(code);
            }
        }
        return [...codes].map(code => {
            const action = new vscode.CodeAction('IRIS — Explain ' + code, vscode.CodeActionKind.QuickFix);
            action.command = { title: action.title, command: 'iris.explainError', arguments: [code] };
            return action;
        });
    },
};
