// The stream's frame rate follows the viewer's screen, or the viewer's own choice, up to
// the host's --framerate. Linux, on a throwaway X server such as Xvfb; needs python-xlib.
// BROWSER_BIN=/path/to/chrome xvfb-run node tests/frame-rate.mjs ./target/debug/voxl
import './private-display.mjs';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { setTimeout as sleep } from 'node:timers/promises';
import { chromium } from 'playwright-core';

const origin = 'http://127.0.0.1:16878';
const password = randomUUID();
const headers = {
	authorization: 'Basic ' + Buffer.from('test:' + password).toString('base64'),
};
function launch(...extra) {
	return spawn(
		process.argv[2] || process.env.VOXL_BIN || './target/debug/voxl',
		[
			'--backend=x11',
			'--addr=127.0.0.1',
			'--port=16878',
			'--audio-enabled=false',
			'--enable-clipboard=false',
			'--file-transfers=none',
			...extra,
		],
		{ env: { ...process.env, VOXL_PASSWORD: password }, stdio: 'ignore' }
	);
}
// Something on the desktop that changes 200 times a second.
const motion = spawn(
	'python3',
	[
		'-c',
		`
import itertools, os, sys, threading, time
# However the test ends, this goes with it.
threading.Thread(target=lambda: (sys.stdin.read(), os._exit(0)), daemon=True).start()
from Xlib import X, display
d = display.Display()
s = d.screen()
w = s.root.create_window(0, 0, 320, 240, 0, X.CopyFromParent, override_redirect=1)
w.map()
gc = w.create_gc()
start = time.monotonic()
for i in itertools.count():
    gc.change(foreground=(i * 0x10305) & 0xffffff)
    w.fill_rectangle(gc, 0, 0, 320, 240)
    d.sync()
    time.sleep(max(0, start + i / 200 - time.monotonic()))
`,
	],
	{ stdio: ['pipe', 'ignore', 'inherit'] }
);

async function until(what, check) {
	const end = Date.now() + 10_000;
	for (;;) {
		// oxlint-disable-next-line no-await-in-loop
		if (await check()) return;
		if (Date.now() > end) throw new Error('timed out: ' + what);
		// oxlint-disable-next-line no-await-in-loop
		await sleep(50);
	}
}
/** Nothing in it while the host isn't up. */
const stats = () =>
	fetch(origin + '/stats', { headers })
		.then((r) => r.json())
		.catch(() => ({}));
const limit = (fps) =>
	until(
		`a limit of ${fps} fps`,
		async () => (await stats()).frame_rate === fps
	);
/** Frames a second the host really sends. */
async function sent() {
	const [a, t] = [await stats(), performance.now()];
	await sleep(2500);
	const b = await stats();
	return ((b.encoded - a.encoded) * 1000) / (performance.now() - t);
}

let app = launch('--framerate=120');
let browser;
const errors = [];
async function open(hz, storage) {
	const context = await browser.newContext({
		httpCredentials: { username: 'test', password, origin },
		storageState: storage,
	});
	const page = await context.newPage();
	page.setDefaultTimeout(10_000);
	page.on('pageerror', (e) => errors.push(e.message));
	// A screen of this rate, whose times are rounded and which misses some refreshes.
	await page.addInitScript((rate) => {
		window.hz = rate;
		window.sent = [];
		let refresh = 0;
		if (rate)
			window.requestAnimationFrame = (f) =>
				setTimeout(() => {
					refresh += refresh % 5 ? 1 : 3;
					f(1000 + Math.round((refresh * 1000) / window.hz));
				});
		window.Worker = class extends Worker {
			postMessage(m, ...args) {
				if (m.t === 'send' && m.d.startsWith('fr,')) window.sent.push(m.d);
				super.postMessage(m, ...args);
			}
		};
	}, hz);
	await page.goto(origin);
	return page;
}
async function openSettings(page) {
	// The toolbar shows itself when the pointer comes near.
	await page.mouse.move(page.viewportSize().width - 20, 12);
	await page.click('#settings-btn');
}
const texts = (page) =>
	page.$$eval('#frame-rate option', (all) => all.map((o) => o.text));
const moveTo = (page, hz) =>
	page.evaluate((rate) => {
		window.hz = rate;
		document.dispatchEvent(new Event('visibilitychange'));
	}, hz);

try {
	browser = await chromium.launch({
		executablePath: process.env.BROWSER_BIN,
		args: ['--disable-background-networking'],
	});
	await until('the host', async () => (await stats()).clients);

	// The browser's own animation frames: headless Chromium's screen has 60 Hz.
	const real = await open(0);
	await limit(60);
	let fps = await sent();
	assert.ok(fps > 55 && fps < 64, `${fps} fps for a 60 Hz screen`);
	await openSettings(real);
	assert.deepEqual(await texts(real), [
		'Match this screen (60 fps)',
		'30 fps',
		'60 fps',
		'90 fps',
		'120 fps (host limit)',
	]);
	await real.selectOption('#frame-rate', '30');
	await limit(30);
	fps = await sent();
	assert.ok(fps > 27 && fps < 33, `${fps} fps with 30 chosen`);
	await real.selectOption('#frame-rate', '120');
	await limit(120);
	fps = await sent();
	assert.ok(fps > 100, `${fps} fps with 120 chosen`);
	console.log('Matching a 60 Hz screen and choosing a rate passed');

	// The choice is kept, and is sent again to a host that restarted.
	await real.selectOption('#frame-rate', '30');
	const saved = await real.context().storageState();
	const gone = once(app, 'exit');
	app.kill();
	await gone;
	await real.waitForSelector('#status', { state: 'visible' });
	app = launch('--framerate=120');
	await until('the host again', async () => (await stats()).clients?.length);
	await limit(30);
	await real.context().close();
	const again = await open(0, saved);
	await limit(30);
	await again.context().close();
	console.log('Remembering the choice and reconnecting passed');

	// Two viewers: the faster screen decides, until it goes.
	const slow = await open(59.94);
	await limit(60);
	const fast = await open(74.97);
	await limit(75);
	await moveTo(fast, 100);
	await limit(100);
	await moveTo(fast, 164.9);
	await limit(120);
	assert.equal((await texts(fast))[0], 'Match this screen (120 fps)');
	assert.equal(await fast.evaluate(() => window.sent.at(-1)), 'fr,165');
	// Going down takes a second reading that agrees.
	await moveTo(fast, 72);
	assert.equal((await stats()).frame_rate, 120);
	await limit(72);
	await fast.context().close();
	await limit(60);
	assert.deepEqual(await slow.evaluate(() => window.sent), ['fr,60']);
	await slow.context().close();
	console.log('Several viewers and changing screens passed');

	const ended = once(app, 'exit');
	app.kill();
	await ended;
	app = launch('--framerate=60', '--read-only');
	await until('the read-only host', async () => (await stats()).clients);
	const watcher = await open(50, saved);
	await limit(30);
	await openSettings(watcher);
	await watcher.selectOption('#frame-rate', '');
	await limit(50);
	assert.deepEqual(errors, []);
	console.log('Read-only viewers passed');
} finally {
	await browser?.close();
	motion.kill();
	app.kill();
}
