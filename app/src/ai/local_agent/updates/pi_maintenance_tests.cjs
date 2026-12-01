const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn, spawnSync } = require('node:child_process');
const { createInterface } = require('node:readline');
const { test } = require('node:test');

const script = path.join(__dirname, 'pi_maintenance.cjs');
const packageName = '@earendil-works/pi-coding-agent';
const fixture = `
const fs = require('node:fs');
const path = require('node:path');
const { createInterface } = require('node:readline');
const mode = process.argv[2];
const manifest = require('./package.json');
if (mode === '--version') {
    if (!process.env.PI_OFFLINE) process.exit(1);
    console.log(manifest.version);
} else if (mode === 'update') {
    if (process.env.PI_OFFLINE || process.env.PRIVATE_MODEL_KEY || process.env.PI_SELF_UPDATE_COMMAND ||
        process.env.HTTPS_PROXY || process.argv[3] !== '--no-approve' || process.argv.length !== 4) process.exit(1);
    switch (manifest.behavior) {
        case 'network': console.error('Could not download managed installer: connection interrupted'); process.exit(1);
        case 'npm': console.error('npm ci exited with code 2'); process.exit(2);
        case 'upgrade':
        case 'incompatible':
            manifest.version = '1.7.0';
            const root = process.env.PI_MANAGED_INSTALL_ROOT;
            if (root) {
                const modules = path.join(root, 'releases', '1.7.0', 'node_modules');
                const next = path.join(modules, manifest.name);
                fs.mkdirSync(next, { recursive: true });
                fs.mkdirSync(path.join(modules, '.bin'));
                fs.copyFileSync(__filename, path.join(next, 'cli.cjs'));
                fs.writeFileSync(path.join(next, 'package.json'), JSON.stringify(manifest));
                fs.symlinkSync(path.join(next, 'cli.cjs'), path.join(modules, '.bin', 'pi'));
                fs.writeFileSync(path.join(root, 'current-version'), '1.7.0\\n');
            } else {
                fs.writeFileSync(path.join(__dirname, 'package.json'), JSON.stringify(manifest));
            }
            break;
    }
} else {
    const args = process.argv.slice(2);
    if (!process.env.PI_OFFLINE || !args.includes('--no-session') || !args.includes('--no-approve')) process.exit(1);
    createInterface({ input: process.stdin }).on('line', (line) => {
        const { id, type } = JSON.parse(line);
        const data = { model: { id: 'maintenance', provider: 'warp-local', baseUrl: 'http://127.0.0.1:1/v1', api: 'openai-completions' }, entries: [], leafId: null,
            sessionId: '00000000-0000-0000-0000-000000000000', messageCount: 0 };
        const success = type !== 'clear_queue' || manifest.version === '1.6.0' || manifest.behavior !== 'incompatible';
        console.log(JSON.stringify({ type: 'response', command: type, id, success, data }));
    });
}
`;

async function installation(t, behavior) {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'warp-pi-test '));
    const root = path.join(directory, 'prefix');
    const cwd = path.join(directory, 'maintenance');
    fs.mkdirSync(cwd);
    const manifest = path.join(root, 'node_modules', packageName, 'package.json');
    fs.mkdirSync(path.dirname(manifest), { recursive: true });
    fs.writeFileSync(manifest, JSON.stringify({ name: packageName, bin: { pi: 'cli.cjs' }, version: '1.6.0', behavior }));
    const entrypoint = path.join(path.dirname(manifest), 'cli.cjs');
    fs.writeFileSync(entrypoint, fixture);
    const npm = path.join(directory, 'npm-cli.js');
    fs.writeFileSync(npm, `
        const fs = require('node:fs');
        const { npm_config_userconfig: user, npm_config_globalconfig: global } = process.env;
        if (user === global || fs.readFileSync(user, 'utf8') || fs.readFileSync(global, 'utf8')) process.exit(1);
        console.log(${JSON.stringify(path.join(root, 'node_modules'))});
    `);
    const session = path.join(directory, 'manual-session.jsonl');
    fs.writeFileSync(session, 'manual session');
    const child = spawn(process.execPath, [script, 'npm', root, entrypoint, npm], {
        cwd,
        stdio: ['pipe', 'pipe', 'inherit'],
        env: {
            SystemRoot: process.env.SystemRoot,
            PATH: path.dirname(process.execPath),
            PRIVATE_MODEL_KEY: 'fake-model-placeholder',
            PI_SELF_UPDATE_COMMAND: 'fake-project-update-command',
            HTTPS_PROXY: 'http://proxy.invalid',
        },
    });
    const closed = new Promise((resolve) => child.once('close', resolve));
    t.after(async () => {
        child.kill();
        await closed;
        fs.rmSync(directory, { recursive: true, force: true });
    });
    const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    const prepared = JSON.parse((await lines.next()).value);
    assert.deepEqual(prepared, { status: 'prepared', version: '1.6.0', root });
    child.stdin.end('update\n');
    return { lines, session, child };
}

test('a failed release lookup leaves usable Pi and the manual session intact', async (t) => {
    const { lines, session } = await installation(t, 'network');

    assert.deepEqual(JSON.parse((await lines.next()).value), { status: 'network', version: '1.6.0' });
    assert.equal(fs.readFileSync(session, 'utf8'), 'manual session');
});

test('a package manager failure keeps the previous RPC usable', async (t) => {
    const { lines } = await installation(t, 'npm');

    assert.deepEqual(JSON.parse((await lines.next()).value), { status: 'package', version: '1.6.0' });
});

test('an upgrade requires a working RPC handshake even when its version is newer', async (t) => {
    const { lines, session } = await installation(t, 'incompatible');

    assert.deepEqual(JSON.parse((await lines.next()).value), { status: 'incompatible' });
    assert.equal(fs.readFileSync(session, 'utf8'), 'manual session');
});

test('a successful self-update verifies the newly installed package', async (t) => {
    const { lines } = await installation(t, 'upgrade');

    assert.deepEqual(JSON.parse((await lines.next()).value), { status: 'updated', version: '1.7.0' });
});

test('Pi fetch and npm TLS can reach only the release and registry destinations', async () => {
    const child = spawn(process.execPath, ['-e', `
        const assert = require('node:assert/strict');
        const net = require('node:net');
        const https = require('node:https');
        const attempts = [];
        net.Socket.prototype.connect = function (...args) {
            const [options] = Array.isArray(args[0]) ? args[0] : args;
            attempts.push([options.host, Number(options.port)]);
            throw new Error('fixture connection');
        };
        require(${JSON.stringify(script)});
        (async () => {
            await assert.rejects(fetch('https://pi.dev/api/latest-version'));
            await assert.rejects(fetch('https://model.invalid/v1/chat/completions'), { code: 'WARP_PI_MAINTENANCE_POLICY' });
            assert.throws(() => https.get('https://registry.npmjs.org/package'), /fixture connection/);
            assert.throws(() => https.get('https://unapproved.invalid/package'), { code: 'WARP_PI_MAINTENANCE_POLICY' });
            assert.throws(() => https.get('https://registry.npmjs.org:444/package'), { code: 'WARP_PI_MAINTENANCE_POLICY' });
            assert.deepEqual(attempts, [['pi.dev', 443], ['registry.npmjs.org', 443]]);
        })().catch((error) => { console.error(error); process.exitCode = 1; });
    `], { stdio: ['ignore', 'ignore', 'inherit'], env: { ...process.env, WARP_PI_MAINTENANCE: 'update' } });

    assert.equal(await new Promise((resolve) => child.once('close', resolve)), 0);
});

const guestOptions = { skip: process.platform !== 'linux' || !process.env.WSL_DISTRO_NAME };
const guestScript = fs.readFileSync(path.join(__dirname, '../wsl_pi.sh'), 'utf8').replaceAll('\r\n', '\n');

test('WSL deletes only the requested idle session and allows retry', guestOptions, (t) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'warp-session-test-'));
    t.after(() => fs.rmSync(root, { recursive: true, force: true }));
    const { randomUUID } = require('node:crypto');
    const id = randomUUID();
    const dir = path.join(root, 'sessions', id);
    const sibling = path.join(root, 'sessions', randomUUID());
    for (const target of [dir, sibling]) {
        fs.mkdirSync(target, { recursive: true, mode: 0o700 });
        fs.writeFileSync(path.join(target, 'history.jsonl'), 'transcript');
    }
    const { username, uid } = os.userInfo();
    const args = ['-c', guestScript, 'warp-local-agent', 'delete', process.env.WSL_DISTRO_NAME,
        username, String(uid), '', root, id];
    const held = spawnSync('/usr/bin/flock', [path.join(dir, 'session.lock'), '/bin/sh', ...args]);
    assert.equal(held.status, 1);
    assert.equal(fs.readFileSync(path.join(dir, 'history.jsonl'), 'utf8'), 'transcript');
    assert.equal(spawnSync('/bin/sh', args).status, 0);
    assert.equal(spawnSync('/bin/sh', args).status, 0);
    assert.equal(fs.existsSync(dir), false);
    assert.equal(fs.readFileSync(path.join(sibling, 'history.jsonl'), 'utf8'), 'transcript');
});

async function managedInstallation(t, behavior, { manualPi = false, staleLock = false } = {}) {
    const namespace = ['-Urpf', '--mount-proc'];
    if (spawnSync('/usr/bin/unshare', [...namespace, '/usr/bin/true']).status !== 0) {
        t.skip('The guest does not allow an isolated process namespace.');
        return;
    }
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'warp-wsl-pi-'));
    const bin = path.join(directory, 'bin');
    const install = path.join(directory, 'install');
    const modules = path.join(install, 'releases', '1.6.0', 'node_modules');
    const packageDirectory = path.join(modules, packageName);
    fs.mkdirSync(bin);
    fs.mkdirSync(packageDirectory, { recursive: true });
    fs.mkdirSync(path.join(modules, '.bin'));
    fs.writeFileSync(path.join(packageDirectory, 'cli.cjs'), fixture, { mode: 0o700 });
    fs.writeFileSync(path.join(packageDirectory, 'package.json'), JSON.stringify({
        name: packageName, bin: { pi: 'cli.cjs' }, version: '1.6.0', behavior,
    }));
    fs.symlinkSync(path.join(packageDirectory, 'cli.cjs'), path.join(modules, '.bin', 'pi'));
    fs.writeFileSync(path.join(bin, 'pi'), '#!/bin/sh\nexit 99\n', { mode: 0o700 });
    fs.writeFileSync(path.join(install, 'managed-install.json'), JSON.stringify({
        kind: 'pi-managed-install', layout: 'releases-v1', schemaVersion: 1,
    }));
    fs.writeFileSync(path.join(install, 'current-version'), '1.6.0\n');
    if (staleLock) {
        const lock = path.join(install, 'update.lock');
        fs.mkdirSync(lock);
        fs.utimesSync(lock, 1, 1);
    }
    const child = spawn('/usr/bin/unshare', [...namespace, '/bin/sh', '-c', `
        node=$1 path=$2 home=$3 script=$4 lines=$5 manual=$6
        if [ "$manual" = yes ]; then
            /usr/bin/mkfifo "$home/ready" || exit 1
            "$node" -e 'process.title="pi-rpc";require("node:fs").writeFileSync(process.argv[1],"ready\\n");setInterval(()=>{},1000)' "$home/ready" &
            owner=$!
            IFS= read -r ready < "$home/ready" || exit 1
            trap 'kill "$owner" 2>/dev/null' EXIT
        fi
        /bin/sh -c "$script" warp-local-agent update "$WSL_DISTRO_NAME" \
            "$(/usr/bin/id -un)" "$(/usr/bin/id -u)" test.scope "$home/state" "$path" "$lines"
        if [ "$manual" = yes ]; then kill -0 "$owner" || exit 1; fi
    `, 'warp-pi-test', process.execPath, `${bin}:${path.dirname(process.execPath)}:/usr/bin:/bin`,
    directory, guestScript, String(fs.readFileSync(script, 'utf8').trimEnd().split('\n').length), manualPi ? 'yes' : 'no'], {
        stdio: ['pipe', 'pipe', 'inherit'],
    });
    const closed = new Promise((resolve) => child.once('close', resolve));
    t.after(async () => {
        child.stdin.end();
        await closed;
        fs.rmSync(directory, { recursive: true, force: true });
    });
    const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    child.stdin.on('error', () => {});
    child.stdin.write(fs.readFileSync(script));
    return { lines, child, install, closed };
}

test('WSL reports a still-running manual Pi as busy', guestOptions, async (t) => {
    const fixture = await managedInstallation(t, 'upgrade', { manualPi: true });
    if (!fixture) return;

    assert.deepEqual(JSON.parse((await fixture.lines.next()).value), { status: 'busy' });
    assert.equal(await fixture.closed, 0);
});

test('WSL verifies the retained compatible release after an incompatible update', guestOptions, async (t) => {
    const fixture = await managedInstallation(t, 'incompatible');
    if (!fixture) return;
    assert.deepEqual(JSON.parse((await fixture.lines.next()).value), {
        status: 'prepared', version: '1.6.0', root: fixture.install,
    });
    fixture.child.stdin.end('update\n');

    assert.deepEqual(JSON.parse((await fixture.lines.next()).value), {
        status: 'incompatible', previous_available: true,
    });
});

test('WSL allows Pi to retry after an interrupted managed update', guestOptions, async (t) => {
    const fixture = await managedInstallation(t, 'upgrade', { staleLock: true });
    if (!fixture) return;
    assert.equal(JSON.parse((await fixture.lines.next()).value).status, 'prepared');
    fixture.child.stdin.end('update\n');

    assert.deepEqual(JSON.parse((await fixture.lines.next()).value), { status: 'updated', version: '1.7.0' });
});
