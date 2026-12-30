const test = require('node:test');
const assert = require('node:assert/strict');
const { buildSync } = require('esbuild');
const path = require('node:path');
const fs = require('node:fs');
const os = require('node:os');

const disposable = { dispose() {} };
const settings = new Map();
const errors = [];
const executed = [];
const vscode = {
    debug: { breakpoints: [] },
    StatusBarAlignment: { Left: 1 },
    commands: { executeCommand: (...call) => { executed.push(call); return Promise.resolve(); } },
    Uri: {
        file: fsPath => ({ fsPath, scheme: 'file', toString: () => fsPath }),
    },
    languages: { createDiagnosticCollection: () => ({ clear() {}, set() {}, delete() {}, dispose() {} }) },
    EventEmitter: class { fire() {} },
    window: {
        createStatusBarItem: () => ({ show() {}, hide() {}, dispose() {} }),
        showErrorMessage: msg => { errors.push(msg); return Promise.resolve(); },
        showWarningMessage: msg => { errors.push(msg); return Promise.resolve(); },
    },
    workspace: {
        textDocuments: [],
        getWorkspaceFolder() {},
        getConfiguration: () => ({ get: (key, fallback) => settings.get(key) ?? fallback }),
    },
};

// Bundle the production modules with the same compiler as the extension.
// The small editor stub is just for the API boundaries used in each test.
const js = buildSync({
    stdin: {
        contents: ['debugAdapter', 'discovery', 'problems', 'commands', 'reports', 'runner', 'testController', 'targets', 'install']
            .map(name => "export * from './" + name + "';").join('\n'),
        resolveDir: path.resolve(__dirname, '../src'),
    },
    bundle: true, platform: 'node', format: 'cjs', external: ['vscode'], write: false,
}).outputFiles[0].text;
const bundle = {};
new Function('module', 'require', js)(bundle, id => id === 'vscode' ? vscode : require(id));
const iris = bundle.exports;

test('discovery masks nested comments, literals and methods and locates the actual function', () => {
    const source = [
        '/* 😀 /* nested */', 'def test_fake() {} */',
        'val text = "ignore', 'def test_string() {}";',
        'impl Vehicle {', '    def test_method() {}', '}',
        'def test_parameter(arg: i64) {}', 'def __hidden() {}',
        '', '@tag("x") pub async def test_real() {}', 'def main() {}',
    ].join('\r\n');
    assert.deepEqual(iris.discoverFunctions(source), [
        { name: 'test_real', isTest: true, line: 10, column: 24 },
        { name: 'main', isTest: false, line: 11, column: 4 },
    ]);
});

test('attach validation rejects conflicting and non-positive PIDs', () => {
    for (const config of [{}, { pid: 0 }, { pid: -2 }, { processId: 'abc' }, { target: '  ' },
        { native: false, pid: 42 }, { processId: 1, target: 'remote' }]) {
        assert.ok(iris.validateAttach(config));
    }
    for (const config of [{ processId: '101' }, { pid: 101 }, { target: 'localhost:4444' }]) {
        assert.equal(iris.validateAttach(config), undefined);
    }
});

test('F5 uses the active file and honors debug settings', () => {
    const uri = vscode.Uri.file(path.resolve('a folder/main.iris'));
    vscode.window.activeTextEditor = { document: { uri, languageId: 'iris' } };
    settings.set('debug.native', true);
    const provider = new iris.IrisDebugConfigurationProvider(() => 'iris');
    const config = provider.resolveDebugConfiguration(undefined, {});
    assert.equal(config.program, uri.fsPath);
    assert.equal(config.native, true);
    assert.equal(iris.functionLaunch(uri, 'test_ok').native, false);
    assert.equal(iris.functionLaunch(uri, 'test_ok').stopOnEntry, true);
    settings.clear();
});

test('F5 traces a program only when it can stop there', async t => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'iris f5 '));
    t.after(() => { fs.rmSync(dir, { recursive: true }); vscode.debug.breakpoints = []; settings.clear(); });
    const file = (name, text) => { fs.writeFileSync(path.join(dir, name), text); return vscode.Uri.file(path.join(dir, name)); };
    file('main.iris', 'bring std.math\npub bring "part.iris"\ndef main() -> i64 { 0 }\n');
    const part = file('part.iris', 'pub def pick() -> i64 { 1 }\n');
    const other = file('other.iris', 'def main() -> i64 { 0 }\n');
    const folder = { uri: vscode.Uri.file(dir) };
    const provider = new iris.IrisDebugConfigurationProvider(() => process.execPath);
    const launch = extra => provider.resolveDebugConfigurationWithSubstitutedVariables(folder,
        { request: 'launch', program: 'main.iris', ...extra });
    const stopIn = (uri, enabled = true) => { vscode.debug.breakpoints = [{ enabled, location: { uri } }]; };

    settings.set('run.args', ['--camera', '0', 7]);
    const quick = await launch({});
    assert.equal(quick.noDebug, true);
    assert.deepEqual(quick.args, ['--camera', '0']);
    assert.deepEqual((await launch({ args: ['a b'] })).args, ['a b']);
    settings.clear();
    for (const traced of [{ noDebug: false }, { stopOnEntry: true }, { native: true }, { entryFunction: 'test_ok' }]) {
        assert.ok(!(await launch(traced)).noDebug, JSON.stringify(traced));
    }
    settings.set('debug.runWithoutBreakpoints', false);
    assert.equal((await launch({})).noDebug, undefined);
    settings.clear();

    stopIn(other);
    assert.equal((await launch({})).noDebug, true, 'a breakpoint in another program');
    stopIn(part, false);
    assert.equal((await launch({})).noDebug, true, 'a disabled breakpoint');
    stopIn(part);
    assert.equal((await launch({})).noDebug, undefined, 'a breakpoint in a brought file');
    assert.equal(await launch({ args: ['x'] }), null);
    assert.match(errors.at(-1), /without breakpoints/);
    stopIn(other);
    file('main.iris', 'bring tools.shapes\ndef main() -> i64 { 0 }\n');
    assert.equal((await launch({})).noDebug, undefined, 'packages can hold any file');
});

test('arguments keep quoted spaces and Windows paths, and reach the program after --', () => {
    assert.deepEqual(iris.splitArgs(' --camera 0  "a file.txt" --name="b c" \'d "e\' "" C:\\new\\x '),
        ['--camera', '0', 'a file.txt', '--name=b c', 'd "e', '', 'C:\\new\\x']);
    assert.deepEqual(iris.splitArgs('  '), []);
    const none = { get: (_, fallback) => fallback };
    assert.deepEqual(iris.buildRunArgs('m.iris', 'run', none, undefined, ['-x']), ['run', 'm.iris', '--', '-x']);
    assert.deepEqual(iris.buildRunArgs('m.iris', 'run', none), ['run', 'm.iris']);
});

test('running again restarts the program, and stopping ends what it started', async t => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'iris run '));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 }));
    const uri = vscode.Uri.file(path.join(dir, 'main.iris'));
    fs.writeFileSync(uri.fsPath, '');
    // Node plays the compiler: `node run main.iris` starts this file, and it starts a program of its own.
    fs.writeFileSync(path.join(dir, 'run'), `
        const { spawn } = require('node:child_process');
        const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore' });
        console.log('program ' + child.pid + ' ' + process.argv.slice(2).join(','));
        setInterval(() => {}, 1000);`);
    let text = '';
    const output = { clear() { text = ''; }, show() {}, append(s) { text += s; }, appendLine(s) { text += s + '\n'; } };
    const until = async (check, what) => {
        for (let i = 0; i < 200; i++) { if (check()) { return; } await new Promise(r => setTimeout(r, 50)); }
        assert.fail('no ' + what + ': ' + text);
    };
    const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
    const pid = () => Number(/program (\d+)/.exec(text)[1]);
    const runner = new iris.ProgramRunner(() => process.execPath, output);
    const first = runner.run(uri, ['a']);
    await until(() => /program \d+ main.iris|program \d+ .*main\.iris,--,a/.test(text), 'output while it runs');
    const one = pid();
    assert.ok(alive(one));
    const second = runner.run(uri);
    await first;
    await until(() => /program \d+/.test(text) && pid() !== one, 'second program');
    const two = pid();
    await until(() => !alive(one), 'end of the first program');
    await runner.stop();
    await second;
    await until(() => !alive(two), 'end of the second program');
    assert.match(text, /Stopped/);
    assert.deepEqual(executed.filter(c => c[1] === 'iris.running').map(c => c[2]), [true, false, true, false]);
});

test('every changed IRIS file is saved before a run', async () => {
    const saved = [];
    const doc = (name, isDirty = true) => ({ uri: vscode.Uri.file(path.resolve(name)), isDirty, save: async () => { saved.push(name); return true; } });
    vscode.workspace.textDocuments = [doc('main.iris'), doc('part.iris'), doc('notes.txt'), doc('clean.iris', false)];
    assert.ok(await iris.savedIrisFile(vscode.Uri.file(path.resolve('main.iris'))));
    assert.deepEqual(saved, ['main.iris', 'part.iris']);
    vscode.workspace.textDocuments = [];
});

test('report pages cannot run scripts or load anything', () => {
    for (const page of [iris.reportPage('<svg></svg>'), iris.reportPage('<html><head><title>x</title></head><body></body></html>')]) {
        assert.match(page, /<head><meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'">/);
    }
});

test('the manifest and the code name the same things', () => {
    const manifest = JSON.parse(fs.readFileSync(path.resolve(__dirname, '../package.json'), 'utf8'));
    const code = fs.readFileSync(path.resolve(__dirname, '../src/extension.ts'), 'utf8');
    const { commands, menus, keybindings, walkthroughs, configuration } = manifest.contributes;
    const known = new Set(commands.map(c => c.command));
    for (const command of known) { assert.ok(code.includes("registerCommand('" + command + "'"), 'not registered: ' + command); }
    for (const { command } of [...Object.values(menus).flat(), ...keybindings]) {
        assert.ok(!command || known.has(command), 'unknown command in a menu: ' + command);
    }
    for (const step of walkthroughs.flatMap(w => w.steps)) {
        assert.ok(fs.existsSync(path.resolve(__dirname, '..', step.media.markdown)), step.media.markdown);
        for (const [, command] of step.description.matchAll(/command:([\w.]+)/g)) { assert.ok(known.has(command), command); }
    }
    const sources = fs.readdirSync(path.resolve(__dirname, '../src'))
        .map(f => fs.readFileSync(path.resolve(__dirname, '../src', f), 'utf8')).join('\n');
    const inMenus = JSON.stringify(menus);
    for (const key of Object.keys(configuration.properties)) {
        // The language client reads iris.trace.server itself.
        assert.ok(key === 'iris.trace.server' || sources.includes("'" + key.slice(5) + "'") || inMenus.includes('config.' + key), 'a setting nothing reads: ' + key);
    }
});

test('launch rejects missing files, native named entries and cancelled saves', async t => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'iris launch '));
    t.after(() => fs.rmSync(dir, { recursive: true }));
    const folder = { uri: vscode.Uri.file(dir) };
    const provider = new iris.IrisDebugConfigurationProvider(() => 'iris');
    const launch = extra => provider.resolveDebugConfigurationWithSubstitutedVariables(folder,
        { request: 'launch', program: 'main.iris', ...extra });
    assert.equal(await launch({}), null);
    const uri = vscode.Uri.file(path.join(dir, 'main.iris'));
    fs.writeFileSync(uri.fsPath, 'def main() -> i64 { 0 }');
    assert.equal(await launch({ native: true, entryFunction: 'test_ok' }), null);
    assert.equal(await launch({ args: [1] }), null);
    vscode.workspace.textDocuments = [{ uri, isDirty: true, save: async () => false }];
    assert.equal(await launch({}), null);
    assert.match(errors.at(-1), /saved/);
    vscode.workspace.textDocuments = [];
});

test('compiler diagnostics preserve drive letters, warning codes and exact JSON spans', () => {
    const main = path.resolve('a folder/main.iris');
    const text = '\x1b[31merror[E0100]\x1b[0m: no name\n --> ' + main + ':3:5\n   |\n 3 |     example\n   |     ^^^^^^^\n' +
        'warning[W0001]: unused\n --> helper.iris:6:2\n' +
        JSON.stringify({ code: 'E0101', level: 'error', message: 'mismatch', spans: [
            { file_name: main, is_primary: true, line_start: 9, line_end: 9, column_start: 4, column_end: 12 }] });
    const problems = iris.parseProblems(text, main);
    assert.equal(problems.length, 3);
    assert.deepEqual(problems.map(p => [p.severity, p.code, p.line, p.column, p.endColumn]), [
        ['error', 'E0100', 3, 5, 12], ['warning', 'W0001', 6, 2, 3], ['error', 'E0101', 9, 4, 12],
    ]);
    assert.equal(problems[0].file, main);
    assert.equal(problems[1].file, path.resolve('a folder/helper.iris'));
});

test('compiler previews retain independent contents for same-name files', () => {
    const a = vscode.Uri.file('/a/main.iris.ir');
    const b = vscode.Uri.file('/b/main.iris.ir');
    iris.emitProvider.update(a, 'first');
    iris.emitProvider.update(b, 'second');
    iris.emitProvider.update(a, 'updated');
    assert.equal(iris.emitProvider.provideTextDocumentContent(a), 'updated');
    assert.equal(iris.emitProvider.provideTextDocumentContent(b), 'second');
    iris.emitProvider.close(a);
    assert.equal(iris.emitProvider.provideTextDocumentContent(a), '');
});

test('debug tests wait for their own exit, preserve stderr and skip an early stop', async () => {
    let factory, terminated, cancel, session;
    vscode.debug = {
        registerDebugAdapterTrackerFactory(_, f) { factory = f; return disposable; },
        onDidTerminateDebugSession(fn) { terminated = fn; return disposable; },
        startDebugging(_, configuration) { session = { configuration }; return true; },
        stopDebugging() {},
    };
    const token = { onCancellationRequested(fn) { cancel = fn; return disposable; } };
    const start = () => iris.debugTest(vscode.Uri.file('test.iris'), 'test_ok', token, {}, () => {});
    let done = false;
    const promise = start().then(result => { done = true; return result; });
    const tracker = factory.createDebugAdapterTracker(session);
    terminated({ configuration: {} });
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(done, false);
    tracker.onDidSendMessage({ type: 'event', event: 'output', body: { category: 'stderr', output: 'panic' } });
    tracker.onDidSendMessage({ type: 'event', event: 'exited', body: { exitCode: 101 } });
    terminated(session);
    assert.deepEqual(await promise, { code: 101, error: 'panic' });
    const stopped = start();
    terminated(session);
    assert.equal((await stopped).cancelled, true);
    const aborted = start();
    cancel();
    assert.equal((await aborted).cancelled, true);
});

test('the install button takes the release that the extension is made for', () => {
    const manifest = require('../package.json');
    const cargo = fs.readFileSync(path.resolve(__dirname, '../../Cargo.toml'), 'utf8');
    assert.equal(manifest.irisCompiler, cargo.match(/^version = "([^"]+)"/m)[1], 'raise irisCompiler with the compiler');
    for (const [platform, shell, script] of [['win32', 'powershell.exe', 'install.ps1'], ['linux', 'bash', 'install.sh'], ['darwin', 'bash', 'install.sh']]) {
        const command = iris.installCommand(platform);
        const tag = 'v' + manifest.irisCompiler;
        assert.equal(command.shell, shell);
        // Script and compiler are of one release, and nothing of a branch that may change is run.
        assert.equal(command.script, `https://raw.githubusercontent.com/Eclipse-Softworks/IRIS/${tag}/installer/${script}`);
        assert.ok(command.args.at(-1).includes(command.script) && command.args.at(-1).includes(tag + ' '));
        assert.ok(!/master|main\b/.test(command.args.at(-1)));
        // The options exist in the installer.
        const source = fs.readFileSync(path.resolve(__dirname, '../../installer', script), 'utf8');
        for (const option of platform === 'win32' ? ['Version', 'NoVscode', 'Yes'] : ['--version', '--no-vscode', '--yes']) {
            assert.ok(source.includes(option) && command.args.at(-1).includes(option), option);
        }
    }
});
