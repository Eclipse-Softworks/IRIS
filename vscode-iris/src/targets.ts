import * as path from 'path';
import * as vscode from 'vscode';

export type FileTarget = vscode.Uri | string | undefined;

export function targetUri(target: FileTarget): vscode.Uri | undefined {
    if (typeof target === 'string') {
        return path.isAbsolute(target) ? vscode.Uri.file(target) : vscode.Uri.parse(target);
    }
    return target ?? vscode.window.activeTextEditor?.document.uri;
}

/**
 * Commands and F5 must never silently execute the previous on-disk version.
 * That includes the files the program brings, so every changed IRIS file is saved.
 */
export async function savedIrisFile(target?: FileTarget): Promise<vscode.Uri | undefined> {
    const uri = targetUri(target);
    if (!uri || uri.scheme !== 'file' || !uri.fsPath.endsWith('.iris')) {
        void vscode.window.showWarningMessage('Open or save an IRIS file with the .iris extension first.');
        return;
    }
    for (const doc of vscode.workspace.textDocuments) {
        if (doc.isDirty && doc.uri.scheme === 'file' && doc.uri.fsPath.endsWith('.iris') && !await doc.save()) {
            void vscode.window.showWarningMessage(`IRIS cancelled because ${path.basename(doc.uri.fsPath)} could not be saved.`);
            return;
        }
    }
    return uri;
}
