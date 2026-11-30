const childProcess = require('node:child_process');
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');
const readline = require('node:readline');

const PACKAGE = '@earendil-works/pi-coding-agent';
const VERSION = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[\w.-]+)?(?:\+[\w.-]+)?$/;
const RELEASE = 'https://pi.dev/api/latest-version';
const REGISTRY = 'registry.npmjs.org';
const PROBE_MODEL = { id: 'maintenance', name: 'maintenance', contextWindow: 32768, maxTokens: 4096 };
const PROBE_URL = 'http://127.0.0.1:1/v1';

function samePath(left, right) {
    const normalized = (value) => {
        const real = fs.realpathSync(value);
        return process.platform === 'win32' ? real.toLowerCase() : real;
    };
    return normalized(left) === normalized(right);
}

function inside(root, candidate) {
    const relative = path.relative(root, candidate);
    return relative !== '..' && !relative.startsWith(`..${path.sep}`) && !path.isAbsolute(relative);
}

function policyError() {
    const error = new Error('Warp blocked a request outside Pi maintenance');
    error.code = 'WARP_PI_MAINTENANCE_POLICY';
    return error;
}

function restrictMaintenanceChildren(mode, root, npm) {
    // Node's fetch and the npm HTTPS agent both connect through this method, including redirects.
    const connect = net.Socket.prototype.connect;
    net.Socket.prototype.connect = function (...args) {
        const [options] = Array.isArray(args[0]) ? args[0] : args;
        if (mode !== 'update' || Number(options?.port) !== 443 ||
            !['pi.dev', REGISTRY].includes(options.host) ||
            (options.servername && options.servername !== options.host)) {
            throw policyError();
        }
        return connect.apply(this, args);
    };

    const fetch = globalThis.fetch;
    globalThis.fetch = async (input, init) => {
        const url = new URL(input instanceof Request ? input.url : input);
        if (mode !== 'update' || url.origin !== 'https://pi.dev' ||
            (url.href !== RELEASE && !/^\/api\/installer\/releases\/[^/]+\/package(?:-lock)?\.json$/.test(url.pathname))) {
            throw policyError();
        }
        const response = await fetch(input, { ...init, redirect: 'error' });
        if (url.href === RELEASE && response.ok) {
            const release = await response.clone().json();
            if (typeof release.version !== 'string' || !VERSION.test(release.version) ||
                (release.packageName !== undefined && release.packageName !== PACKAGE)) {
                throw policyError();
            }
        }
        return response;
    };

    // npm can otherwise invoke Git for dependencies, outside the Node transport guard.
    for (const name of ['spawn', 'spawnSync', 'execFile', 'execFileSync', 'exec', 'execSync', 'fork']) {
        const spawn = childProcess[name];
        childProcess[name] = (file, args, options) => {
            if (mode !== 'update' || !Array.isArray(args) || !['spawn', 'spawnSync'].includes(name)) {
                throw policyError();
            }
            if (file === 'npm' && root && args[0] === 'ci') {
                return spawn(process.execPath, [npm, ...args], options);
            }
            if (root && path.isAbsolute(file) && inside(root, file) &&
                file.endsWith(`${path.sep}node_modules${path.sep}.bin${path.sep}pi`) &&
                args.length === 1 && args[0] === '--version') {
                return spawn(process.execPath, [fs.realpathSync(file), ...args], options);
            }
            if (!root && file === process.execPath && args[0] === npm &&
                (args.includes('root') || (args.includes('install') && args.includes('--ignore-scripts')))) {
                return spawn(file, args, options);
            }
            throw policyError();
        };
    }
    require('node:module').syncBuiltinESMExports();
}

function installedPi(kind, root, release) {
    let packageRoot = root;
    if (kind === 'managed') {
        const marker = JSON.parse(fs.readFileSync(path.join(root, 'managed-install.json'), 'utf8'));
        if (marker.kind !== 'pi-managed-install' || marker.layout !== 'releases-v1' || marker.schemaVersion !== 1) {
            throw new Error('Unrecognized installation');
        }
        release ??= fs.readFileSync(path.join(root, 'current-version'), 'utf8').trim();
        if (!VERSION.test(release)) throw new Error('Invalid release pointer');
        packageRoot = path.join(root, 'releases', release);
    }
    const modules = path.join(packageRoot, 'node_modules');
    packageRoot = path.join(modules, PACKAGE);
    // Links into another installation can be used for normal launches but cannot be updated here.
    if (path.relative(packageRoot, fs.realpathSync(packageRoot))) throw new Error('Linked installation');
    const manifest = JSON.parse(fs.readFileSync(path.join(packageRoot, 'package.json'), 'utf8'));
    if (manifest.name !== PACKAGE || !VERSION.test(manifest.version) || (release && release !== manifest.version)) {
        throw new Error('Unrecognized package');
    }
    const entry = fs.realpathSync(path.resolve(packageRoot, manifest.bin.pi));
    if (!inside(packageRoot, entry) || !fs.statSync(entry).isFile()) throw new Error('Invalid entrypoint');
    if (kind === 'managed' && !samePath(entry, path.join(modules, '.bin', 'pi'))) {
        throw new Error('The managed launcher changed');
    }
    return { entry, packageRoot, version: manifest.version };
}

function guestPiIsActive(root) {
    for (const pid of fs.readdirSync('/proc')) {
        if (!/^\d+$/.test(pid) || Number(pid) === process.pid) continue;
        const directory = `/proc/${pid}`;
        let name;
        try {
            name = fs.readFileSync(`${directory}/comm`, 'utf8').trim();
            if (name === 'pi-rpc' || name === 'pi') return true;
            if (name !== 'node' && name !== 'nodejs' && !name.startsWith('npm')) continue;
            const args = fs.readFileSync(`${directory}/cmdline`, 'utf8').split('\0').filter(Boolean);
            if (!args.length || args.some((arg) => arg === 'pi-rpc' || arg === 'pi')) return true;
            if (args.some((arg) => arg.includes(PACKAGE) || arg.includes(`${root}/`))) return true;
            for (const arg of args.slice(1)) {
                if (['pi', 'pi-rpc', 'rpc-entry.js'].includes(path.basename(arg))) return true;
            }
        } catch (error) {
            if (error.code !== 'ENOENT' && (!name || /^(?:node|npm|pi)/.test(name))) return true;
        }
    }
    return false;
}

function managedUpdateInProgress(root) {
    try {
        const lock = fs.statSync(path.join(root, 'update.lock'));
        // Pi's installer can reclaim a stale lock after its previous process is gone.
        return Date.now() - lock.mtimeMs < 30_000;
    } catch (error) {
        return error.code !== 'ENOENT';
    }
}

function childEnvironment(root, npm, mode) {
    const directory = process.cwd();
    const agent = path.join(directory, 'profile');
    const userConfig = path.join(directory, 'user.npmrc');
    const globalConfig = path.join(directory, 'global.npmrc');
    fs.mkdirSync(agent, { recursive: true });
    fs.writeFileSync(userConfig, '');
    fs.writeFileSync(globalConfig, '');
    fs.writeFileSync(path.join(agent, 'settings.json'), JSON.stringify(root ? {} : {
        npmCommand: [process.execPath, npm],
    }));
    fs.writeFileSync(path.join(agent, 'models.json'), JSON.stringify({ providers: {
        'warp-local': { api: 'openai-completions', apiKey: 'offline-probe', baseUrl: PROBE_URL, models: [PROBE_MODEL] },
    } }));
    const env = {
        PATH: process.env.PATH,
        HOME: directory,
        USERPROFILE: directory,
        APPDATA: directory,
        LOCALAPPDATA: directory,
        XDG_CONFIG_HOME: directory,
        XDG_DATA_HOME: directory,
        XDG_CACHE_HOME: directory,
        TEMP: directory,
        TMP: directory,
        TMPDIR: directory,
        PI_CODING_AGENT_DIR: agent,
        NODE_OPTIONS: `--require ${JSON.stringify(__filename.replaceAll('\\', '/'))}`,
        WARP_PI_MAINTENANCE: mode,
        WARP_PI_MAINTENANCE_ROOT: root ?? '',
        WARP_PI_MAINTENANCE_NPM: npm,
        npm_config_userconfig: userConfig,
        npm_config_globalconfig: globalConfig,
        npm_config_cache: path.join(directory, 'cache'),
        npm_config_registry: `https://${REGISTRY}/`,
        npm_config_audit: 'false',
        npm_config_fund: 'false',
        npm_config_ignore_scripts: 'true',
        npm_config_update_notifier: 'false',
    };
    if (process.platform === 'win32') {
        env.SystemRoot = process.env.SystemRoot;
        env.SystemDrive = path.parse(process.env.SystemRoot).root.slice(0, 2);
        env.ComSpec = path.join(process.env.SystemRoot, 'System32', 'cmd.exe');
    }
    if (mode !== 'update') env.PI_OFFLINE = '1';
    return env;
}

function supportedVersion(version) {
    const [, major, minor] = VERSION.exec(version) ?? [];
    return Number(major) > 1 || (Number(major) === 1 && Number(minor) >= 6);
}

async function probe(pi, env) {
    if (!supportedVersion(pi.version)) return false;
    const version = childProcess.spawnSync(process.execPath, [pi.entry, '--version'], {
        env, encoding: 'utf8', timeout: 12_000, windowsHide: true,
    });
    if (version.status !== 0 || version.stdout.trim() !== pi.version) return false;
    const child = childProcess.spawn(process.execPath, [pi.entry, '--mode', 'rpc', '--no-session',
        '--no-approve', '--no-extensions', '--no-mcp', '--no-skills', '--no-prompt-templates',
        '--provider', 'warp-local', '--model', PROBE_MODEL.id], {
        env, stdio: ['pipe', 'pipe', 'ignore'], windowsHide: true,
    });
    const closed = new Promise((resolve) => child.once('close', resolve));
    child.on('error', () => {});
    child.stdin.on('error', () => {});
    const timer = setTimeout(() => child.kill(), 12_000);
    const stream = readline.createInterface({ input: child.stdout });
    try {
        const events = stream[Symbol.asyncIterator]();
        const requests = [
            ['get_state'], ['set_auto_retry', { enabled: false }],
            ['set_auto_compaction', { enabled: false }], ['get_entries'], ['clear_queue'], ['abort'],
        ];
        for (const [type, args] of requests) {
            const id = `warp-maintenance-${type}`;
            child.stdin.write(`${JSON.stringify({ id, type, ...args })}\n`);
            let event;
            do {
                const line = await events.next();
                if (line.done) return false;
                event = JSON.parse(line.value);
            } while (event.type !== 'response' || event.id !== id);
            if (event.success !== true || event.command !== type) return false;
            if (type === 'get_state' && (event.data?.model?.id !== PROBE_MODEL.id ||
                event.data.model.provider !== 'warp-local' || event.data.model.baseUrl !== PROBE_URL ||
                event.data.model.api !== 'openai-completions' || event.data.messageCount !== 0 ||
                !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(event.data.sessionId))) return false;
            if (type === 'get_entries' && (!Array.isArray(event.data?.entries) ||
                (event.data.leafId !== null && typeof event.data.leafId !== 'string'))) {
                return false;
            }
        }
        return true;
    } catch {
        return false;
    } finally {
        clearTimeout(timer);
        stream.close();
        child.kill();
        await closed;
    }
}

function result(status, version, root, previousAvailable) {
    process.stdout.write(`${JSON.stringify({ status, version, root, previous_available: previousAvailable })}\n`);
}

async function update() {
    const [kind, root, entry, npm] = process.argv.slice(2);
    const managed = kind === 'managed';
    const probeEnv = childEnvironment(managed ? root : undefined, npm, 'probe');
    if (!managed) probeEnv.npm_config_prefix = root;
    let before;
    try {
        before = installedPi(kind, root);
        if (!samePath(before.entry, entry) || !supportedVersion(before.version)) return result('unsupported');
        fs.accessSync(before.packageRoot, fs.constants.W_OK);
        fs.accessSync(managed ? root : path.dirname(before.packageRoot), fs.constants.W_OK);
        if (!managed) {
            const npmRoot = childProcess.spawnSync(process.execPath, [npm, 'root', '-g'], {
                env: probeEnv, encoding: 'utf8', timeout: 12_000, windowsHide: true,
            });
            if (npmRoot.status !== 0 || !samePath(npmRoot.stdout.trim(), path.join(root, 'node_modules'))) {
                return result('unsupported');
            }
        }
    } catch {
        return result('unsupported');
    }
    if (managed && (managedUpdateInProgress(root) || guestPiIsActive(root))) {
        return result('busy');
    }
    const ready = await probe(before, probeEnv);
    result('prepared', ready ? before.version : undefined, root);
    const control = readline.createInterface({ input: process.stdin });
    const permit = await control[Symbol.asyncIterator]().next();
    control.close();
    if (permit.value !== 'update') return;
    if (managed && (managedUpdateInProgress(root) || guestPiIsActive(root))) return result('busy');

    const env = { ...probeEnv, WARP_PI_MAINTENANCE: 'update' };
    delete env.PI_OFFLINE;
    if (managed) env.PI_MANAGED_INSTALL_ROOT = root;
    const updated = childProcess.spawnSync(process.execPath, [before.entry, 'update', '--no-approve'], {
        env, encoding: 'utf8', windowsHide: true, maxBuffer: 512 * 1024,
    });
    if (updated.error || updated.signal) return result('interrupted');
    let after;
    let compatible = false;
    try {
        after = installedPi(kind, root);
        compatible = await probe(after, probeEnv);
    } catch {
        // The package manager can leave the active launcher incomplete.
    }
    if (!compatible) {
        let previousAvailable;
        if (managed && ready) {
            previousAvailable = false;
            try {
                previousAvailable = await probe(installedPi(kind, root, before.version), probeEnv);
            } catch {
                // Pi may have removed the previous release during cleanup.
            }
        }
        return result('incompatible', undefined, undefined, previousAvailable);
    }
    if (updated.status !== 0) {
        const output = `${updated.stderr}\n${updated.stdout}`;
        if (/Could not determine latest|Could not download managed|ENOTFOUND|ECONNREFUSED/.test(output)) {
            return result('network', after.version);
        }
        if (/not writable|Update .* yourself|using the package manager|EACCES|EPERM/.test(output)) {
            return result('unsupported');
        }
        if (/npm .*exited with code|npm error|npm ERR!/.test(output)) return result('package', after.version);
        return result('failed', after.version);
    }
    result(after.version === before.version ? 'current' : 'updated', after.version);
}

if (require.main === module) {
    update().catch(() => result('failed'));
} else {
    restrictMaintenanceChildren(process.env.WARP_PI_MAINTENANCE,
        process.env.WARP_PI_MAINTENANCE_ROOT, process.env.WARP_PI_MAINTENANCE_NPM);
}
