// Takes the pictures for the README: node images/make.cjs [name]
// VS Code runs with an empty profile, and only its own window is photographed. Needs `npm run package`,
// a built compiler (IRIS_EXE for another one), and `npm ci` in docs/book for playwright-core.
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const root = path.resolve(__dirname, '..');
const { _electron } = require(path.resolve(root, '../docs/book/node_modules/playwright-core'));

const win = process.platform === 'win32';
const editor = process.env.VSCODE_EXECUTABLE || path.join(process.env.LOCALAPPDATA ?? '', 'Programs', 'Microsoft VS Code', 'Code.exe');
const compiler = process.env.IRIS_EXE || path.resolve(root, '../target/debug', win ? 'iris.exe' : 'iris');

const ROVER = `// A rover that slows down before it hits something.
record Rover { name: str, speed: f64, battery: i64 }

choice Reading { Distance(f64), Lost }

impl Rover {
    /// The speed that is safe with what the sensor says.
    def safe_speed(self: &Rover, reading: Reading) -> f64 {
        when reading {
            Reading.Distance(metres) => min(self.speed, metres / 2.0),
            Reading.Lost => 0.0,
        }
    }
}

def main() -> i64 {
    val rover = Rover { name: "Khoi", speed: 1.5, battery: 80 }
    var driven = 0.0
    for metres in [4.0, 2.0, 0.5] {
        val speed = rover.safe_speed(Reading.Distance(metres))
        driven = driven + speed
        println(f"{rover.name}: {metres} m ahead, driving at {speed:.2f} m/s")
    }
    0
}
`;

const settings = {
    'iris.executablePath': compiler, 'workbench.colorTheme': 'Default Dark Modern', 'editor.fontSize': 15, 'editor.minimap.enabled': false,
    'editor.fontFamily': 'Cascadia Code, Consolas, monospace', 'window.titleBarStyle': 'custom', 'window.commandCenter': false,
    'workbench.startupEditor': 'none', 'workbench.tips.enabled': false, 'chat.disableAIFeatures': true, 'git.enabled': false,
    'telemetry.telemetryLevel': 'off', 'update.mode': 'none', 'breadcrumbs.enabled': false, 'debug.openDebug': 'openOnDebugBreak',
    'workbench.layoutControl.enabled': false, 'editor.lightbulb.enabled': 'on', 'security.workspace.trust.enabled': false,
    'iris.debug.runWithoutBreakpoints': false, 'workbench.secondarySideBar.defaultVisibility': 'hidden',
    'window.title': '${activeEditorShort} - ${rootName}', 'editor.acceptSuggestionOnEnter': 'off', 'editor.stickyScroll.enabled': false, 'debug.toolBarLocation': 'docked', 'extensions.ignoreRecommendations': true,
};

const line = text => ROVER.split('\n').findIndex(l => l.includes(text)) + 1;

const scenes = {
    // A mistake, with what is wrong and the suggested fix.
    async errors(page) {
        await page.keyboard.press('Control+B');
        await newLineAfter(page, 'driven = driven');
        await page.keyboard.type('val left: str = rover.batery', { delay: 25 });
        await page.locator('.squiggly-error').first().waitFor({ timeout: 60000 });
        await page.keyboard.press('Escape');
        await page.keyboard.press('Control+K');
        await page.keyboard.press('Control+I');
        await page.locator('.monaco-hover-content').first().waitFor({ timeout: 20000 });
    },
    // The fields and methods of a value, while the line is being written.
    async suggestions(page) {
        await page.keyboard.press('Control+B');
        await newLineAfter(page, 'driven = driven');
        await page.keyboard.type('println(rover.', { delay: 60 });
        await page.locator('.suggest-widget.visible .monaco-list-row').first().waitFor({ timeout: 20000 });
    },
    // Stopped at a breakpoint with the variables beside.
    async debugging(page) {
        await go(page, line('driven = driven'), 1);
        await page.keyboard.press('F9');
        await page.keyboard.press('F5');
        await page.locator('.debug-top-stack-frame-line, .debug-focused-stack-frame-line').first().waitFor({ timeout: 90000 });
        await page.keyboard.press('F5');
        await page.waitForTimeout(1500);
    },
};

async function go(page, at, column) {
    await page.keyboard.press('Control+G');
    await page.keyboard.type(`${at}:${column}`);
    await page.keyboard.press('Enter');
}

async function newLineAfter(page, text) {
    await go(page, line(text), 1);
    await page.waitForTimeout(400);
    await page.keyboard.press('Control+Enter');
    await page.waitForTimeout(400);
}

async function shoot(name) {
    const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'iris-picture-'));
    // Its path is in the picture.
    const folder = path.join(win ? process.env.PUBLIC : '/tmp', 'rover');
    if (fs.existsSync(folder)) { throw new Error(folder + ' is there already'); }
    fs.mkdirSync(path.join(profile, 'user', 'User'), { recursive: true });
    fs.mkdirSync(folder);
    fs.writeFileSync(path.join(profile, 'user', 'User', 'settings.json'), JSON.stringify(settings));
    fs.writeFileSync(path.join(folder, 'main.iris'), ROVER);
    const env = { ...process.env };
    delete env.ELECTRON_RUN_AS_NODE;
    for (const key of Object.keys(env)) { if (key.startsWith('VSCODE_')) { delete env[key]; } }
    const vsix = path.join(root, `iris-lang-${require('../package.json').version}.vsix`);
    const cli = path.join(path.dirname(editor), 'bin', win ? 'code.cmd' : 'code');
    spawnSync(`"${cli}" --install-extension "${vsix}" --user-data-dir "${path.join(profile, 'user')}" --extensions-dir "${path.join(profile, 'extensions')}"`, { shell: true, env, stdio: 'ignore' });
    const app = await _electron.launch({
        executablePath: editor, env, timeout: 60000,
        args: ['--user-data-dir=' + path.join(profile, 'user'), '--extensions-dir=' + path.join(profile, 'extensions'),
            '--disable-workspace-trust', '--skip-welcome', '--skip-release-notes',
            '--disable-telemetry', '--disable-updates', '--force-device-scale-factor=1.5', folder, path.join(folder, 'main.iris')],
    });
    try {
        const page = await app.firstWindow();
        await app.evaluate(({ BrowserWindow }) => { BrowserWindow.getAllWindows()[0].setContentSize(1180, 740); });
        await page.locator('.monaco-editor .view-line').first().waitFor({ timeout: 60000 });
        await page.getByText(/IRIS v1/).first().waitFor({ timeout: 60000 });
        await page.waitForTimeout(3000);
        await page.locator('.monaco-editor .view-line').first().click();
        await scenes[name](page);
        await page.waitForTimeout(1200);
        await page.screenshot({ path: path.join(__dirname, name + '.png') });
        console.log(name + '.png');
    } catch (error) {
        await (await app.firstWindow()).screenshot({ path: path.join(os.tmpdir(), name + '-failed.png') }).catch(() => {});
        console.error(name, String(error).split('\n').slice(0, 4).join(' | '), 'see', path.join(os.tmpdir(), name + '-failed.png'));
        process.exitCode = 1;
    } finally {
        await app.close().catch(() => {});
        fs.rmSync(folder, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });
        fs.rmSync(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });
    }
}

(async () => {
    for (const name of process.argv[2] ? [process.argv[2]] : Object.keys(scenes)) { await shoot(name); }
})();
