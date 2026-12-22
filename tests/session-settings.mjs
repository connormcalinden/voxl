// As for camera-extension.mjs, use an isolated X display and free relay port.
// Only loopback, fake devices and a temporary profile are used.
import { listening } from './private-display.mjs';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { chromium } from 'playwright-core';

const root = mkdtempSync(join(tmpdir(), 'voxl-session-'));
const origin = 'http://127.0.0.1:16874';
const env = {
	...process.env,
	XDG_CONFIG_HOME: root,
	VOXL_PASSWORD: randomUUID(),
};
function launch(...extra) {
	return spawn(
		process.argv[2] || process.env.VOXL_BIN || './target/debug/voxl',
		[
			'--backend=x11',
			'--addr=127.0.0.1',
			'--port=16874',
			'--camera-extension',
			'--microphone-extension',
			'--enable-clipboard=false',
			'--audio-enabled=false',
			'--framerate=10',
			...extra,
		],
		{ env, stdio: 'ignore' }
	);
}
let app = launch();
await listening(origin);
let browser;
async function shutdown() {
	const done = once(app, 'exit');
	app.kill();
	await done;
}
try {
	browser = await chromium.launch({
		channel: 'chromium',
		executablePath: process.env.BROWSER_BIN,
		args: [
			'--use-fake-device-for-media-stream=device-count=2',
			'--use-fake-ui-for-media-stream',
			'--disable-background-networking',
		],
	});
	const page = await browser.newPage({
		httpCredentials: { username: 'test', password: env.VOXL_PASSWORD, origin },
		viewport: { width: 1200, height: 840 },
	});
	page.setDefaultTimeout(10000);
	const errors = [];
	page.on('pageerror', (e) => errors.push(e.message));
	await page.addInitScript(() => {
		window.sent = [];
		window.mediaPackets = [];
		window.tracks = [];
		const media = navigator.mediaDevices;
		const capture = media.getUserMedia.bind(media);
		media.getUserMedia = async (constraints) => {
			const stream = await capture(constraints);
			window.tracks.push(...stream.getTracks());
			return stream;
		};
		window.Worker = class extends Worker {
			constructor(...args) {
				super(...args);
				window.viewerWorker = this;
				this.addEventListener('message', (e) => {
					if (e.data.t === 'stats') window.lastStats = e.data;
				});
			}
			postMessage(m, ...args) {
				if (m.t === 'send') window.sent.push(m.d);
				if (m.t === 'sendBin') {
					const type = new Uint8Array(m.d)[m.head ?? 0];
					if ([0x12, 0x13, 0x14].includes(type)) window.mediaPackets.push(type);
				}
				super.postMessage(m, ...args);
			}
		};
	});
	const assertStopped = async () => {
		assert.equal(
			await page.evaluate(
				() =>
					window.tracks.length > 0 &&
					window.tracks.every((t) => t.readyState === 'ended')
			),
			true
		);
	};
	const visible = (selector) =>
		page.waitForSelector(selector, { state: 'visible' });
	const open = async () => {
		await page.mouse.move(page.viewportSize().width - 20, 12);
		await page.click('#settings-btn');
		await visible('#settings');
	};
	await page.goto(origin);
	await visible('#cam-btn');
	await open();
	await page.waitForFunction(() =>
		document.querySelector('#rtt').textContent.includes('ms')
	);
	assert.equal(await page.isVisible('#upgrade'), false);
	await page.waitForFunction(() =>
		['x264 (software)', 'NVENC (hardware)'].includes(
			document.querySelector('#encoder').textContent
		)
	);
	await visible('#encoder');
	// What a Mac reports, one stripe falling back, and an older host.
	const shown = (name) =>
		page.evaluate((encoder) => {
			window.viewerWorker.dispatchEvent(
				new MessageEvent('message', {
					data: { ...window.lastStats, encoder },
				})
			);
			const row = document.querySelector('#encoder-row');
			return row.checkVisibility() && row.lastElementChild.textContent;
		}, name);
	const mixed = 'VideoToolbox + x264 (1/2 hardware)';
	assert.equal(
		await shown('VideoToolbox (hardware)'),
		'VideoToolbox (hardware)'
	);
	assert.equal(await shown(mixed), mixed);
	assert.equal(await shown(null), false);
	await page.check('#pin-stats');
	await visible('#stats');
	await page.click('#cam-test');
	await page.waitForFunction(
		() => document.querySelector('#cam-preview').videoWidth > 0
	);
	await page.click('#mic-test');
	await page.waitForFunction(
		() => document.querySelector('#mic-level').value > 0
	);
	assert.equal(
		await page.evaluate(() =>
			window.sent.some((m) => m === 'mi,1' || m === 'ca,1')
		),
		false
	);
	const saved = await page.evaluate(
		() => document.querySelector('#cam-device').options[2].value
	);
	assert.ok(saved);
	await page.selectOption('#cam-device', saved);
	await page.waitForFunction(
		(id) =>
			document
				.querySelector('#cam-preview')
				.srcObject?.getVideoTracks()[0]
				.getSettings().deviceId === id,
		saved
	);
	await page.selectOption('#mic-device', { index: 1 });
	await page.waitForFunction(
		() => document.querySelector('#mic-level').value > 0
	);
	await page.keyboard.press('Escape');
	await page.waitForFunction(
		() =>
			!document.querySelector('#cam-preview').srcObject &&
			document.querySelector('#mic-level').hidden
	);
	await assertStopped();
	assert.deepEqual(await page.evaluate(() => window.mediaPackets), []);
	// Simulate a late permission result. Cancelled starts must not
	// turn a device back on, or leave a capture track running.
	await page.evaluate(async () => {
		const devices = navigator.mediaDevices;
		const original = devices.getUserMedia.bind(devices);
		const media = await original({ audio: true });
		window.lateTrack = media.getTracks()[0];
		let resolve;
		devices.getUserMedia = () =>
			new Promise((done) => {
				resolve = done;
			});
		const button = document.getElementById('mic-btn');
		button.click();
		button.click();
		resolve(media);
		devices.getUserMedia = original;
	});
	await page.waitForFunction(() => window.lateTrack.readyState === 'ended');
	assert.equal(await page.evaluate(() => window.sent.includes('mi,1')), false);
	console.log(
		'Device selection, local preview, late permission and mic test passed'
	);
	// Saved IDs can be hidden before permission or absent after unplugging.
	// In neither case should a failed exact match retry with the default.
	await page.evaluate(() =>
		localStorage.setItem('voxl-videoinput', 'missing-camera')
	);
	await page.reload();
	await visible('#stats');
	await page.evaluate(() => {
		const devices = navigator.mediaDevices;
		window.enumerate = devices.enumerateDevices.bind(devices);
		devices.enumerateDevices = async () => [
			{ kind: 'videoinput', deviceId: '', label: '' },
		];
	});
	await open();
	await page.waitForFunction(() =>
		document
			.querySelector('#cam-device')
			.selectedOptions[0]?.text.includes('allow access')
	);
	await page.evaluate(() => {
		const devices = navigator.mediaDevices;
		devices.enumerateDevices = window.enumerate;
		devices.dispatchEvent(new Event('devicechange'));
	});
	await page.waitForFunction(() =>
		document
			.querySelector('#cam-device')
			.selectedOptions[0]?.text.includes('unavailable')
	);
	await page.click('#cam-share');
	await page.waitForFunction(() =>
		document.querySelector('#cam-state').textContent.includes('Choose another')
	);
	assert.equal(await page.evaluate(() => window.tracks.length), 0);
	assert.deepEqual(await page.evaluate(() => window.mediaPackets), []);
	assert.equal(await page.evaluate(() => window.sent.includes('ca,1')), false);
	await page.selectOption('#cam-device', saved);
	await page.keyboard.press('Escape');
	console.log('Hidden and missing saved devices passed');
	await page.reload();
	await visible('#stats');
	await open();
	await page.waitForFunction(
		(id) => document.querySelector('#cam-device').value === id,
		saved
	);
	assert.equal(await page.isVisible('#cam-preview'), false);
	await page.click('#cam-share');
	await page.click('#mic-share');
	await page.waitForFunction(
		() => window.sent.includes('mi,1') && window.sent.includes('ca,1')
	);
	await page.selectOption('#cam-device', { index: 1 });
	await page.waitForFunction(
		() => window.sent.filter((m) => m === 'ca,1').length === 2
	);
	await page.selectOption('#mic-device', { index: 0 });
	await page.waitForFunction(
		() => window.sent.filter((m) => m === 'mi,1').length === 2
	);
	await page.click('#release-input');
	await page.waitForFunction(() => document.activeElement.id === 'kbd');
	await page.keyboard.down('Shift');
	await page.mouse.move(500, 400);
	await page.mouse.down();
	await page.evaluate(() => window.dispatchEvent(new Event('blur')));
	await page.mouse.up();
	await page.evaluate(() => {
		document.getElementById('kbd').dispatchEvent(
			new KeyboardEvent('keydown', {
				code: 'ShiftLeft',
				key: 'Shift',
				repeat: true,
			})
		);
	});
	await page.keyboard.up('Shift');
	assert.equal(await page.evaluate(() => window.sent.at(-1)), 'r');
	console.log('Preferences, live switching and input reset passed');
	// Stall the host with the TCP connection still open. No close event
	// arrives until the viewer watchdog gives up on the old socket.
	await page.waitForFunction(() =>
		window.mediaPackets.some((type) => type === 0x12 || type === 0x13)
	);
	app.kill('SIGSTOP');
	try {
		await page.waitForSelector('#status', { state: 'visible', timeout: 15000 });
		assert.equal(await page.isVisible('#cam-btn'), false);
		await assertStopped();
	} finally {
		app.kill('SIGCONT');
	}
	const afterStall = await page.evaluate(() => window.mediaPackets.length);
	await visible('#restore');
	await assertStopped();
	assert.equal(
		await page.evaluate(() => window.mediaPackets.length),
		afterStall
	);
	await page.click('#dismiss');
	assert.equal(await page.getAttribute('#cam-btn', 'aria-pressed'), 'false');
	assert.equal(await page.getAttribute('#mic-btn', 'aria-pressed'), 'false');
	console.log('Stalled socket recovery and Keep off passed');
	await page.evaluate(() => {
		document.getElementById('cam-btn').click();
		document.getElementById('mic-btn').click();
	});
	await page.waitForFunction(() =>
		document.querySelector('#tools').matches('.mic-on.cam-on')
	);
	await shutdown();
	await visible('#status');
	assert.equal(await page.isVisible('#cam-btn'), false);
	await assertStopped();
	const beforeResume = await page.evaluate(() => window.mediaPackets.length);
	app = launch();
	await visible('#restore');
	assert.equal(await page.getAttribute('#cam-btn', 'aria-pressed'), 'false');
	assert.equal(await page.getAttribute('#mic-btn', 'aria-pressed'), 'false');
	assert.equal(await page.evaluate(() => window.sent.at(-1)), 'r');
	await assertStopped();
	assert.equal(
		await page.evaluate(() => window.mediaPackets.length),
		beforeResume
	);
	await page.click('#resume');
	await page.waitForFunction(
		(n) => window.mediaPackets.length > n,
		beforeResume
	);
	await page.waitForFunction(() =>
		document.querySelector('#tools').matches('.mic-on.cam-on')
	);
	await shutdown();
	await visible('#status');
	app = launch('--read-only');
	await page.waitForFunction(() =>
		document.querySelector('#tools').matches('.read-only')
	);
	assert.equal(await page.isVisible('#restore'), false);
	await assertStopped();
	await open();
	assert.equal(await page.isEnabled('#cam-test'), false);
	assert.equal(await page.isEnabled('#mic-share'), false);
	await page.setViewportSize({ width: 340, height: 480 });
	assert.equal(await shown(mixed), mixed);
	assert.ok(
		await page.evaluate(() => {
			const panel = document.querySelector('#settings');
			return (
				panel.scrollWidth === panel.clientWidth &&
				panel.getBoundingClientRect().right <= innerWidth
			);
		})
	);
	await page.keyboard.press('Escape');
	await page.evaluate(() =>
		window.viewerWorker.dispatchEvent(
			new MessageEvent('message', {
				data: {
					t: 'hello',
					w: 1200,
					h: 800,
					viewer: 'updated',
					readOnly: true,
				},
			})
		)
	);
	await visible('#upgrade');
	await page.click('#later');
	assert.equal(await page.isVisible('#upgrade'), false);
	assert.deepEqual(errors, []);
	console.log(
		'Reconnect, opt-in resume, read-only, narrow layout and update notice passed'
	);
} finally {
	await browser?.close();
	app.kill();
	rmSync(root, { recursive: true, force: true });
}
