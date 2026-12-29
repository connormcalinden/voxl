// The on-screen keyboard's key row and the toolbar's Copy on a touch device, against a real
// host on an isolated X display. Only loopback and a temporary profile are used.
import { listening } from './private-display.mjs';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { chromium } from 'playwright-core';

const root = mkdtempSync(join(tmpdir(), 'voxl-touch-'));
const origin = 'http://127.0.0.1:16879';
const env = {
	...process.env,
	XDG_CONFIG_HOME: root,
	VOXL_PASSWORD: randomUUID(),
};
const app = spawn(
	process.env.VOXL_BIN || './target/debug/voxl',
	[
		'--backend=x11',
		'--addr=127.0.0.1',
		'--port=16879',
		'--enable-clipboard=false',
		'--audio-enabled=false',
		'--framerate=10',
	],
	{ env, stdio: 'ignore' }
);
const tap = (ks) => [`k,${ks},1`, `k,${ks},0`];
let browser;
try {
	await listening(origin);
	browser = await chromium.launch({
		channel: 'chromium',
		executablePath: process.env.BROWSER_BIN,
	});
	const context = await browser.newContext({
		httpCredentials: { username: 'test', password: env.VOXL_PASSWORD, origin },
		viewport: { width: 420, height: 800 },
		hasTouch: true,
		isMobile: true,
		permissions: ['clipboard-read', 'clipboard-write'],
	});
	const page = await context.newPage();
	page.setDefaultTimeout(10000);
	const errors = [];
	page.on('pageerror', (e) => errors.push(e.message));
	await page.addInitScript(() => {
		window.sent = [];
		window.Worker = class extends Worker {
			constructor(...args) {
				super(...args);
				window.viewerWorker = this;
				this.addEventListener('message', (e) => {
					if (e.data.t === 'hello') window.ready = true;
				});
			}
			postMessage(m, ...args) {
				if (m.t === 'send') window.sent.push(m.d);
				super.postMessage(m, ...args);
			}
		};
	});
	/** The key messages sent since the last call. */
	const keys = () =>
		page.evaluate(() =>
			window.sent.splice(0).filter((d) => String(d).startsWith('k,'))
		);
	const ctrl = (ks) => ['k,65507,1', ...tap(ks), 'k,65507,0'];
	await page.goto(origin);
	await page.waitForFunction(() => window.ready);
	await page.waitForFunction(
		() => document.querySelector('#surface').getBoundingClientRect().width > 100
	);

	await page.tap('#kb-btn');
	assert.equal(await page.isVisible('#touch-keys'), true);
	assert.equal(await page.isVisible('#tools'), false);
	await keys();
	await page.tap('[data-key=Escape]');
	assert.deepEqual(await keys(), tap(0xff1b));
	await page.keyboard.insertText('hi');
	assert.deepEqual(await keys(), [...tap(0x68), ...tap(0x69)]);
	// A suggestion replaces the end of the word: only the change is sent.
	await page.evaluate(() => {
		const kbd = document.querySelector('#kbd');
		kbd.value = kbd.value.replace('hi', 'hello');
		kbd.dispatchEvent(new InputEvent('input', { inputType: 'insertText' }));
	});
	assert.deepEqual(await keys(), [
		...tap(0xff08),
		...[0x65, 0x6c, 0x6c, 0x6f].flatMap(tap),
	]);
	// Ctrl holds for one key.
	await page.tap('#ctrl-btn');
	await page.keyboard.insertText('a');
	await page.keyboard.insertText('b');
	assert.deepEqual(await keys(), [...ctrl(0x61), ...tap(0x62)]);

	/** Tap `selector`, then answer as the desktop does once it has copied `text`. */
	const copy = async (selector, text) => {
		await page.tap(selector);
		assert.deepEqual(await keys(), ctrl(0x63));
		await page.evaluate(
			(d) =>
				window.viewerWorker.dispatchEvent(
					new MessageEvent('message', { data: { t: 'clip', d } })
				),
			text
		);
		await page.waitForFunction(
			async (d) => (await navigator.clipboard.readText()) === d,
			text
		);
	};
	await copy('[data-key=Copy]', 'from the key row');
	await page.tap('[data-key=Hide]');
	assert.equal(await page.isVisible('#touch-keys'), false);
	assert.equal(await page.isVisible('#tools'), true);

	// A double-tap may select a word, so the toolbar offers to copy it.
	assert.equal(await page.isVisible('#copy-btn'), false);
	const box = await page.locator('#surface').boundingBox();
	const x = box.x + box.width / 2,
		y = box.y + box.height / 2;
	await page.touchscreen.tap(x, y);
	await page.touchscreen.tap(x, y);
	await page.waitForSelector('#copy-btn', { state: 'visible' });
	await keys();
	await copy('#copy-btn', 'from the toolbar');
	assert.equal(await page.isVisible('#copy-btn'), false);

	// Losing the desktop puts the keys away.
	await page.tap('#kb-btn');
	assert.equal(await page.isVisible('#touch-keys'), true);
	app.kill();
	await page.waitForSelector('#touch-keys', { state: 'hidden' });
	assert.deepEqual(errors, []);
	console.log('touch keyboard: ok');
} finally {
	await browser?.close();
	if (app.exitCode === null && app.signalCode === null) {
		const done = once(app, 'exit');
		app.kill();
		await done;
	}
	rmSync(root, { recursive: true, force: true });
}
