// How far behind the desktop the viewer is when the network loses packets, over the WebSocket
// and over QUIC. Everything is real but the desktop: voxl captures an Xvfb with a moving
// picture (bench/loadgen.c) that has the time drawn into it, Chromium decodes it, and the
// link between them is the kernel's own (bench/lossy/net.sh), so TCP and UDP lose alike.
// It all runs in namespaces of its own and touches no real network, screen or session.
//
//   VOXL=target/release/voxl node tests/quic-loss.mjs [--loss=0,1,3,5] [--via=websocket,quic]
//     [--seconds=12] [--rounds=1] [--rtt=40] [--rate=100mbit] [--queue=1000]
//     [--fps=60] [--grain=100] [--burst] [--json=file] [--verbose] [--check]
//
// --rate and --queue (in packets) are the narrowest part of the link. --burst loses the same
// share in runs of 5 packets on average.
// --grain: rows of the picture that change like a film; 0 is only scrolling text.
// --check fails if QUIC wasn't used or did worse than the WebSocket at 3% loss and above.
/* oxlint-disable eslint/no-await-in-loop -- one case at a time, or they'd disturb each other */
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	openSync,
	readdirSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from 'node:fs';
import { loadavg, tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

const root = fileURLToPath(new URL('..', import.meta.url));
const [W, H] = [1280, 720];
const { values: opt } = parseArgs({
	options: {
		loss: { type: 'string', default: '0,1,3,5' },
		via: { type: 'string', default: 'websocket,quic' },
		seconds: { type: 'string', default: '12' },
		rounds: { type: 'string', default: '1' },
		rtt: { type: 'string', default: '40' },
		rate: { type: 'string', default: '100mbit' },
		queue: { type: 'string', default: '1000' },
		fps: { type: 'string', default: '60' },
		grain: { type: 'string', default: '100' },
		burst: { type: 'boolean', default: false },
		json: { type: 'string' },
		verbose: { type: 'boolean', default: false },
		check: { type: 'boolean', default: false },
		inside: { type: 'string' },
	},
});
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
const run = (cmd, ...args) => {
	const r = spawnSync(cmd, args, { encoding: 'utf8' });
	if (r.status !== 0)
		throw new Error(`${cmd} ${args.join(' ')}: ${r.error ?? r.stderr}`);
	return r.stdout;
};
const skip = (why) => {
	console.log('Skipped the lossy link test: ' + why);
	process.exit(0);
};
const has = (cmd) => spawnSync('sh', ['-c', `command -v ${cmd}`]).status === 0;
const netns = (name) => ['ip', 'netns', 'exec', name];
/** Processor time the host has used, ms (in ticks of 10 ms). */
const cpu = (pid) => {
	const f = readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1].split(' ');
	return (+f[11] + +f[12]) * 10;
};
const n = (v, width, digits = 0) => v.toFixed(digits).padStart(width);
const at = (sorted, q) => sorted[Math.floor((sorted.length - 1) * q)] ?? NaN;

if (!opt.inside) await outside();
else {
	await inside(opt.inside);
	process.exit();
}

async function outside() {
	const voxl = process.env.VOXL || join(root, 'target/release/voxl');
	const xvfb = process.env.XVFB || 'Xvfb';
	if (process.platform !== 'linux') skip('it needs Linux');
	if (!existsSync(voxl)) skip(`no ${voxl}; build it or set VOXL`);
	for (const cmd of ['unshare', 'ip', 'tc', 'gcc', xvfb])
		if (!has(cmd)) skip(`no ${cmd}`);
	const isolate = ['-Urnmpi', '--fork', '--kill-child', '--mount-proc'];
	const netem = 'ip link set lo up && tc qdisc add dev lo root netem loss 1%';
	if (spawnSync('unshare', [...isolate, 'sh', '-c', netem]).status !== 0)
		skip('no unprivileged network namespaces with netem here');
	const dir = mkdtempSync(join(tmpdir(), 'voxl-lossy-'));
	try {
		run(
			'gcc',
			'-O2',
			'-w',
			'-o',
			join(dir, 'loadgen'),
			join(root, 'bench/loadgen.c'),
			'-lX11',
			'-lXext'
		);
		mkdirSync(join(dir, 'home'));
		// Nothing of the real session gets in: not its display, sound, bus or settings.
		const env = {
			PATH: process.env.PATH,
			LANG: 'C.UTF-8',
			HOME: join(dir, 'home'),
			XDG_RUNTIME_DIR: join(dir, 'home'),
			TMPDIR: dir,
			DISPLAY: ':77',
			VOXL: voxl,
			XVFB: xvfb,
			PLAYWRIGHT_BROWSERS_PATH:
				process.env.PLAYWRIGHT_BROWSERS_PATH ||
				join(process.env.HOME, '.cache/ms-playwright'),
			...(process.env.BROWSER_BIN && { BROWSER_BIN: process.env.BROWSER_BIN }),
		};
		// The browser and this script are in the viewer's network.
		const enter =
			'mount -t tmpfs none /tmp/.X11-unix && "$0" up && exec ip netns exec viewer "$@"';
		const child = spawn(
			'unshare',
			[
				...isolate,
				'sh',
				'-c',
				enter,
				join(root, 'bench/lossy/net.sh'),
				process.execPath,
				fileURLToPath(import.meta.url),
				...process.argv.slice(2),
				'--inside=' + dir,
			],
			{ stdio: 'inherit', env }
		);
		const stop = () => child.kill('SIGKILL');
		process.once('SIGINT', stop).once('SIGTERM', stop);
		[process.exitCode] = await once(child, 'exit');
		process.exitCode ??= 1;
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

async function inside(dir) {
	const net = join(root, 'bench/lossy/net.sh');
	const log = openSync(join(dir, 'log'), 'a');
	const start = (cmd, ...args) =>
		spawn(cmd, args, { stdio: ['ignore', log, log] });
	const screen = `${W}x${H}x24`;
	start(process.env.XVFB, ':77', '-screen', '0', screen, '-shmem', '-nolock');
	for (let i = 0; !existsSync('/tmp/.X11-unix/X77'); i++) {
		if (i > 50) throw new Error('Xvfb: ' + readFileSync(join(dir, 'log')));
		await sleep(100);
	}
	start(join(dir, 'loadgen'), W, H, opt.fps, 3600, 0, 0, opt.grain);

	const { chromium } = await import('playwright-core');
	const executablePath =
		process.env.BROWSER_BIN || newest(chromium.executablePath());
	const origin = 'http://10.77.1.2:7901';
	const probe = readFileSync(join(root, 'bench/lossy/probe.js'), 'utf8');

	const measure = async (via, loss, seed) => {
		// Kernel generators with seeds close together lose alike: spread them.
		seed = createHash('sha256').update(String(seed)).digest().readUInt32BE();
		const link = [opt.rtt / 2, opt.rate, opt.queue, seed];
		run(net, 'loss', loss, ...link, opt.burst ? 'burst' : '');
		const host = start(
			...netns('host'),
			process.env.VOXL,
			'--addr=0.0.0.0',
			'--port=7901',
			'--encoder=x264',
			'--enable-basic-auth=false',
			'--audio-enabled=false',
			'--enable-clipboard=false',
			`--framerate=${opt.fps}`,
			'--quic=' + (via === 'quic')
		);
		const browser = await chromium.launch({
			executablePath,
			args: [
				'--no-sandbox',
				'--unsafely-treat-insecure-origin-as-secure=' + origin,
			],
		});
		try {
			const page = await browser.newPage({ viewport: { width: W, height: H } });
			const shown = [];
			const stats = [];
			const logs = [];
			const from = [];
			if (opt.verbose) {
				page.on('console', (m) => console.log('  page:', m.text()));
				page.on('pageerror', (e) => console.log('  page:', e));
			}
			await page.exposeFunction('benchMessage', (m) => {
				if (m.t === 'shown') shown.push(...m.shown);
				else if (m.t === 'stats') stats.push({ ...m, at: Date.now() });
				else logs.push(m);
			});
			await page.addInitScript(() => {
				new BroadcastChannel('bench').addEventListener('message', (e) =>
					window.benchMessage(e.data)
				);
			});
			// Not by changing the script on its way: Chromium wouldn't know where it came from,
			// and keep its worker off the local network.
			page.on('worker', (w) => w.evaluate(probe).catch(() => {}));
			const until = async (what, ok, ms = 20_000) => {
				const end = Date.now() + ms;
				while (!ok()) {
					if (Date.now() > end) throw new Error('no ' + what);
					await sleep(100);
				}
			};
			for (let i = 0; ; i++) {
				try {
					await page.goto(origin + '/?present=canvas');
					break;
				} catch (e) {
					if (i > 20) throw e;
					await sleep(300);
				}
			}
			await until('picture', () => shown.length > 10);
			let transport = 'websocket';
			if (via === 'quic') {
				await until(
					'QUIC',
					() => stats.at(-1)?.transport === 'quic',
					10_000
				).catch(() => {});
				transport = stats.at(-1)?.transport ?? 'websocket';
			}
			// The bitrate control settles.
			await sleep(4000);
			const sentBefore = wire();
			const cpuBefore = cpu(host.pid);
			from[0] = Date.now();
			await sleep(opt.seconds * 1000);
			from[1] = Date.now();
			const sent = wire();
			const cpuMs = cpu(host.pid) - cpuBefore;
			await sleep(300);
			const mine = stats.filter((s) => s.at > from[0] && s.at <= from[1] + 200);
			if (opt.verbose) {
				for (const m of logs) console.log('  viewer:', m.s);
				console.log('  last stats:', JSON.stringify(stats.at(-1)));
			}
			const secs = (from[1] - from[0]) / 1000;
			return {
				via,
				transport,
				// Seconds on QUIC: it may have gone back to the WebSocket.
				quic: mine.filter((s) => s.transport === 'quic').length / mine.length,
				loss: +loss,
				lost:
					(sent.lost - sentBefore.lost) /
					(sent.packets - sentBefore.packets + sent.lost - sentBefore.lost),
				wireKbps: ((sent.bytes - sentBefore.bytes) * 8) / 1000 / secs,
				packetBytes:
					(sent.bytes - sentBefore.bytes) / (sent.packets - sentBefore.packets),
				cpu: cpuMs / 10 / secs,
				reported: mine.at(-1)?.lossPct,
				recovered: mine.at(-1)?.recovered,
				load: loadavg()[0],
				...summary(shown, from[0], from[1]),
			};
		} finally {
			await browser.close();
			host.kill('SIGTERM');
			if (host.exitCode === null)
				await Promise.race([once(host, 'exit'), sleep(3000)]);
			host.kill('SIGKILL');
		}
	};
	/** What the router sent on to the viewer so far. */
	const wire = () => {
		const [q] = JSON.parse(
			run(
				...netns('router'),
				'tc',
				'-s',
				'-j',
				'qdisc',
				'show',
				'dev',
				'to-viewer'
			)
		);
		return { bytes: q.bytes, packets: q.packets, lost: q.drops };
	};

	const results = [];
	console.log(
		`${W}x${H} at ${opt.fps} fps, ${opt.rtt} ms round trip, ${opt.rate}, ` +
			`${opt.burst ? 'bursty' : 'random'} loss both ways, ${opt.seconds} s each`
	);
	console.log(
		'loss  via        delay ms: p50   p95   p99 | on screen: p50   p95   max |  fps  >100ms gaps | Mbit/s  real loss  host CPU'
	);
	for (let round = 0; round < opt.rounds; round++)
		for (const loss of opt.loss.split(','))
			for (const via of opt.via.split(',')) {
				let r;
				try {
					r = await measure(via, loss, 1000 * (round + 1) + Number(loss));
				} catch (e) {
					console.log(readFileSync(join(dir, 'log'), 'utf8').slice(-3000));
					throw e;
				}
				results.push(r);
				const name =
					via === 'quic' && r.quic < 1 ? `quic(${n(r.quic * 100, 0)}%)` : via;
				console.log(
					`${loss.padStart(3)}%  ${name.padEnd(12)}    ${n(r.p50, 6)}${n(r.p95, 6)}${n(r.p99, 6)} |` +
						`         ${n(r.age50, 6)}${n(r.age95, 6)}${n(r.ageMax, 6)} |${n(r.fps, 5)}${n(r.gaps, 14)} |` +
						`${n(r.wireKbps / 1000, 7, 1)}${n(r.lost * 100, 9, 1)}% ${n(r.cpu, 8)}%`
				);
				if (opt.verbose) console.log('  ', JSON.stringify(r));
				if (r.unread)
					console.log(`      ${r.unread} frames with an unreadable clock`);
			}
	if (opt.json) writeFileSync(opt.json, JSON.stringify(results, null, '\t'));
	if (opt.verbose)
		console.log(readFileSync(join(dir, 'log'), 'utf8').slice(-6000));
	if (opt.check) {
		const mean = (via, loss, key) => {
			const of = results.filter((r) => r.via === via && r.loss === loss);
			return of.reduce((sum, r) => sum + r[key], 0) / of.length;
		};
		for (const r of results)
			if (r.via === 'quic' && r.quic < 1)
				throw new Error(`QUIC was not used all the time at ${r.loss}% loss`);
		for (const loss of new Set(results.map((r) => r.loss)))
			if (
				loss >= 3 &&
				!(mean('quic', loss, 'age95') < mean('websocket', loss, 'age95'))
			)
				throw new Error(`QUIC is no better at ${loss}% loss`);
	}
}

/** This Chromium, or if Playwright's own isn't installed the newest one that is. */
function newest(path) {
	if (existsSync(path)) return path;
	const [, cache, inFolder] = path.match(/^(.*)\/chromium-\d+\/(.*)$/);
	return (
		readdirSync(cache)
			.filter((d) => /^chromium-\d+$/.test(d))
			.toSorted((a, b) => b.localeCompare(a, 'en', { numeric: true }))
			.map((d) => join(cache, d, inFolder))
			.find(existsSync) ?? path
	);
}

/**
 * Delay of the frames shown, and the age of what is on screen at every millisecond: a frame
 * that is never shown has no delay, but it makes the one before it stay and grow old.
 */
function summary(shown, from, to) {
	const good = shown.filter(([, delay]) => delay < 60_000);
	const mine = good.filter(([now]) => now >= from && now < to);
	const delays = mine.map(([, delay]) => delay).toSorted((a, b) => a - b);
	const ages = [];
	let next = 0;
	let last;
	let gaps = 0;
	for (let t = from; t < to; t++) {
		for (; next < good.length && good[next][0] <= t; next++) {
			const f = good[next];
			if (last && f[0] >= from && f[0] - last[0] > 100) gaps++;
			last = f;
		}
		if (last) ages.push(t - last[0] + last[1]);
	}
	ages.sort((a, b) => a - b);
	return {
		p50: at(delays, 0.5),
		p95: at(delays, 0.95),
		p99: at(delays, 0.99),
		age50: at(ages, 0.5),
		age95: at(ages, 0.95),
		ageMax: at(ages, 1),
		fps: new Set(mine.map(([, , id]) => id)).size / ((to - from) / 1000),
		gaps,
		unread: shown.length - good.length,
	};
}
