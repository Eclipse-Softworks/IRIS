const assert = require('node:assert/strict');
const vscode = require('vscode');

async function waitFor(check, label) {
    const deadline = Date.now() + 25000;
    while (Date.now() < deadline) {
        const result = check();
        if (result) { return result; }
        await new Promise(resolve => setTimeout(resolve, 50));
    }
    throw new Error('Timed out waiting for ' + label);
}

exports.run = async () => {
    const folder = vscode.workspace.workspaceFolders[0];
    const uri = vscode.Uri.joinPath(folder.uri, 'main.iris');
    const doc = await vscode.workspace.openTextDocument(uri);
    const editor = await vscode.window.showTextDocument(doc);
    assert.equal(doc.languageId, 'iris');
    const extension = vscode.extensions.getExtension('iris-lang.iris-lang');
    await extension.activate();
    const commands = await vscode.commands.getCommands();
    for (const { command } of extension.packageJSON.contributes.commands) {
        assert.ok(commands.includes(command), 'unregistered ' + command);
    }
    const lenses = await vscode.commands.executeCommand('vscode.executeCodeLensProvider', uri, 20);
    const iris = lenses.filter(l => l.command?.command.startsWith('iris.'));
    assert.deepEqual(iris.map(l => [l.range.start.line, l.command.command]), [
        [1, 'iris.debugFunction'], [2, 'iris.runTest'], [2, 'iris.debugTest'],
        [3, 'iris.runFile'], [3, 'iris.debugFile'],
    ]);
    const tasks = await vscode.tasks.fetchTasks({ type: 'iris' });
    for (const name of ['build-debug', 'test-file', 'check-file']) {
        assert.ok(tasks.some(task => task.definition.task === name), 'task ' + name);
    }
    console.log('Commands, CodeLens and tasks passed');
    await editor.edit(edit => edit.replace(new vscode.Range(4, 12, 4, 14), '42'));
    assert.ok(doc.isDirty);

    const messages = [];
    let session;
    const tracker = vscode.debug.registerDebugAdapterTrackerFactory('iris', {
        createDebugAdapterTracker(candidate) {
            session = candidate;
            return { onDidSendMessage(message) { messages.push(message); } };
        },
    });
    const breakpoint = new vscode.SourceBreakpoint(new vscode.Location(uri, new vscode.Position(5, 0)));
    vscode.debug.addBreakpoints([breakpoint]);
    try {
        const f5 = vscode.commands.executeCommand('workbench.action.debug.start');
        const stop = await waitFor(() => messages.find(m => m.event === 'stopped'), 'breakpoint');
        await f5;
        assert.equal(doc.isDirty, false);
        assert.equal(stop.body.reason, 'breakpoint');
        assert.equal(stop.body.line, 6);
        const stack = await session.customRequest('stackTrace', { threadId: 1 });
        assert.equal(stack.stackFrames[0].name, 'main');
        const evaluated = await session.customRequest('evaluate', { expression: 'x', frameId: 0 });
        assert.equal(evaluated.result, '42');
        await session.customRequest('continue', { threadId: 1 });
        await waitFor(() => messages.some(m => m.event === 'terminated'), 'termination');
        assert.ok(messages.some(m => m.event === 'exited' && m.body.exitCode === 0));
        assert.ok(messages.some(m => m.body?.category === 'stdout' && m.body.output === '42\n'));
        console.log('Save, breakpoint, frame, watch, stdout and exit passed');
        await waitFor(() => !vscode.debug.activeDebugSession, 'session end');
        messages.length = 0;
        assert.equal(await vscode.commands.executeCommand('iris.debugTest', uri, 'test_count'), true);
        await waitFor(() => messages.some(m => m.event === 'stopped' && m.body.reason === 'entry'), 'named entry');
        const testStack = await session.customRequest('stackTrace', { threadId: 1 });
        assert.equal(testStack.stackFrames[0].name, 'test_count');
        await session.customRequest('continue', { threadId: 1 });
        await waitFor(() => messages.some(m => m.event === 'exited' && m.body.exitCode === 0), 'test exit');
        await waitFor(() => !vscode.debug.activeDebugSession, 'test session end');
        console.log('Named test debugging passed');
        messages.length = 0;
        await vscode.window.showTextDocument(doc);
        editor.selection = new vscode.Selection(2, 6, 2, 6);
        await vscode.commands.executeCommand('testing.refreshTests');
        const debug = vscode.commands.executeCommand('testing.debugAtCursor');
        await waitFor(() => messages.some(m => m.event === 'stopped'), 'Testing view debugger');
        assert.ok(session.configuration.irisTestId);
        assert.equal(session.configuration.entryFunction, 'test_count');
        await session.customRequest('continue', { threadId: 1 });
        await waitFor(() => messages.some(m => m.event === 'exited' && m.body.exitCode === 0), 'Testing exit');
        await debug;
        await waitFor(() => !vscode.debug.activeDebugSession, 'Testing session termination');
        console.log('Test Explorer debug profile passed');
        if (process.env.IRIS_TEST_NATIVE === '1') {
            messages.length = 0;
            assert.equal(await vscode.commands.executeCommand('iris.debugFileNative', uri), true);
            const native = await waitFor(() => messages.find(m => m.event === 'stopped'), 'native breakpoint');
            const threadId = native.body.threadId;
            const stack = await session.customRequest('stackTrace', { threadId });
            assert.equal(stack.stackFrames[0].line, 6);
            await session.customRequest('continue', { threadId });
            await waitFor(() => !vscode.debug.activeDebugSession, 'native session end');
            console.log('Native breakpoint and continue passed');
        }
    } catch (error) {
        console.error(JSON.stringify(messages.slice(-15)));
        throw error;
    } finally {
        tracker.dispose();
        vscode.debug.removeBreakpoints([breakpoint]);
        if (session && vscode.debug.activeDebugSession?.id === session.id) { await vscode.debug.stopDebugging(session).then(undefined, () => {}); }
    }
    messages.length = 0;
    const quick = vscode.debug.registerDebugAdapterTrackerFactory('iris', {
        createDebugAdapterTracker: () => ({ onDidSendMessage(message) { messages.push(message); } }),
    });
    await vscode.window.showTextDocument(doc);
    await vscode.commands.executeCommand('workbench.action.debug.start');
    await waitFor(() => messages.some(m => m.event === 'terminated'), 'end of a run without breakpoints');
    quick.dispose();
    assert.ok(messages.some(m => m.body?.category === 'stdout' && m.body.output.includes('42')), JSON.stringify(messages));
    assert.ok(messages.some(m => m.event === 'exited' && m.body.exitCode === 0));
    await waitFor(() => !vscode.debug.activeDebugSession, 'end of the session without breakpoints');
    console.log('F5 without breakpoints passed');

    await vscode.window.showTextDocument(doc);
    await vscode.commands.executeCommand('iris.showIR');
    const preview = await waitFor(() => vscode.workspace.textDocuments.find(d =>
        d.uri.scheme === 'iris-emit' && d.getText().includes('main')), 'compiler preview');
    assert.ok(preview.uri.path.endsWith('main.iris.ir'));
    console.log('Compiler preview passed');
    await vscode.commands.executeCommand('iris.stopLsp');
    await vscode.commands.executeCommand('iris.restartLsp');
    const invalid = vscode.Uri.joinPath(folder.uri, 'errors.iris');
    await vscode.workspace.fs.writeFile(invalid, Buffer.from('def main() -> i64 {\n    val unused = 5;\n    0\n}\n'));
    const diagnosticDoc = await vscode.workspace.openTextDocument(invalid);
    await vscode.window.showTextDocument(diagnosticDoc);
    const diagnostic = await waitFor(() => vscode.languages.getDiagnostics(invalid).find(d =>
        d.source === 'iris' && d.range.start.line === 1), 'unused variable diagnostic');
    const actions = await vscode.commands.executeCommand('vscode.executeCodeActionProvider', invalid, diagnostic.range);
    assert.ok(actions.some(a => a.edit && a.kind?.value === 'quickfix'), JSON.stringify(actions));
    console.log('Language server stop, restart and quick fix passed');
    const typing = vscode.Uri.joinPath(folder.uri, 'typing.iris');
    await vscode.workspace.fs.writeFile(typing, Buffer.from('bring std.kv\n\ndef main() -> i64 {\n    val s = kv_open("a")\n    val g = kmeans_f\n    0\n}\n'));
    await vscode.window.showTextDocument(await vscode.workspace.openTextDocument(typing));
    const offered = await vscode.commands.executeCommand('vscode.executeCompletionItemProvider', typing, new vscode.Position(4, 20));
    const kmeans = offered.items.find(i => (i.label.label ?? i.label) === 'kmeans_fit');
    assert.ok(kmeans, 'a function of a module not brought yet');
    assert.equal(kmeans.additionalTextEdits[0].newText.trim(), 'bring std.ml');
    const [place] = await vscode.commands.executeCommand('vscode.executeDefinitionProvider', typing, new vscode.Position(3, 14));
    const library = await vscode.workspace.openTextDocument(place.uri ?? place.targetUri);
    assert.equal(library.languageId, 'iris');
    assert.match(library.lineAt((place.range ?? place.targetRange).start.line).text, /pub def kv_open/);
    console.log('Library completion and definition passed');
    const broken = vscode.Uri.joinPath(folder.uri, 'broken.iris');
    await vscode.workspace.fs.writeFile(broken, Buffer.from('def main() -> i64 {\n  val x = unknown_symbol;\n  x\n}\n'));
    await vscode.commands.executeCommand('iris.checkFile', broken);
    const compilerError = await waitFor(() => vscode.languages.getDiagnostics(broken).find(d =>
        d.code === 'E0100'), 'compiler diagnostics for a different file');
    assert.equal(compilerError.range.start.line, 1);
    assert.equal(compilerError.range.start.character, 10);
    console.log('Check File and precise diagnostic range passed');
    await vscode.workspace.fs.writeFile(vscode.Uri.joinPath(folder.uri, 'host-passed'), Buffer.from('OK'));
};
