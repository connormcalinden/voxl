// Linux smoke test. Use an isolated X display, Chrome for Testing or Brave,
// and npm ci.
// BROWSER_BIN=/path/to/chrome gamescope --backend headless -- node tests/camera-extension.mjs ./target/debug/voxl
import { listening } from './private-display.mjs';
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { chromium } from 'playwright-core';

const binary = process.argv[2] || process.env.VOXL_BIN || './target/debug/voxl';
const root = mkdtempSync(join(tmpdir(), 'voxl-camera-'));
const ext = join(root, 'voxl/camera-extension');
const env = {
	...process.env,
	XDG_CONFIG_HOME: root,
	VOXL_PASSWORD: randomUUID(),
};
const origin = 'http://127.0.0.1:16872';
let app;
let context;

try {
	execFileSync(binary, ['--install-camera-extension=files'], { env });
	app = spawn(
		binary,
		[
			'--camera-extension',
			'--microphone-extension',
			'--backend=x11',
			'--addr=127.0.0.1',
			'--port=16872',
			'--framerate=10',
			'--audio-enabled=false',
			'--enable-clipboard=false',
		],
		{ env, stdio: 'ignore' }
	);
	context = await chromium.launchPersistentContext(join(root, 'profile'), {
		executablePath: process.env.BROWSER_BIN,
		channel: 'chromium',
		args: [
			'--load-extension=' + ext,
			'--disable-extensions-except=' + ext,
			'--use-fake-device-for-media-stream',
			'--use-fake-ui-for-media-stream',
			'--disable-background-networking',
		],
		httpCredentials: { username: 'test', password: env.VOXL_PASSWORD, origin },
	});
	context.setDefaultTimeout(10000);
	await listening(origin);
	assert.equal(app.exitCode, null);
	const viewer = await context.newPage();
	const click = () =>
		viewer.evaluate(() => document.getElementById('cam-btn').click());
	await viewer.goto(origin);
	await viewer.waitForFunction(
		() =>
			getComputedStyle(document.getElementById('cam-btn')).display !== 'none'
	);
	assert.equal(
		await viewer.evaluate(async () =>
			(await navigator.mediaDevices.enumerateDevices()).some(
				(d) => d.label === 'Voxl Camera'
			)
		),
		false
	);
	// Only observe sockets created after the main viewer has connected.
	// Stop both media sockets below without interrupting the desktop.
	const worker = viewer
		.workers()
		.find((w) => new URL(w.url()).pathname === '/worker.js');
	assert.ok(worker);
	await worker.evaluate(() => {
		self.sockets = new Map();
		self.WebSocket = class extends WebSocket {
			constructor(url, ...args) {
				super(url, ...args);
				self.sockets.set(new URL(url).pathname, this);
			}
		};
	});
	await click();
	await viewer.waitForFunction(() =>
		document.getElementById('cam-btn').title.includes('no app')
	);

	// Intercept the whole page locally. No requests or media go to Google.
	const meet = await context.newPage();
	await meet.route('**/*', (route) =>
		route.fulfill({
			contentType: 'text/html',
			body: '<!doctype html><video autoplay muted playsinline></video>',
		})
	);
	await meet.goto('https://meet.google.com/test');
	const start = () =>
		meet.evaluate(async () => {
			const devices = navigator.mediaDevices;
			const cam = (await devices.enumerateDevices()).find(
				(d) => d.label === 'Voxl Camera'
			);
			if (!cam) throw new Error('Voxl Camera missing');
			const mic = (await devices.enumerateDevices()).find(
				(d) => d.label === 'Voxl Microphone'
			);
			if (!mic) throw new Error('Voxl Microphone missing');
			const physical = await devices.getUserMedia({ video: true, audio: true });
			if (physical.getAudioTracks()[0].label === mic.label)
				throw new Error('default mic replaced');
			if (physical.getVideoTracks()[0].label === cam.label)
				throw new Error('default camera replaced');
			physical.getTracks().forEach((t) => t.stop());
			const stream = await devices.getUserMedia({
				video: { deviceId: { exact: cam.deviceId } },
				audio: { deviceId: { exact: mic.deviceId } },
			});
			if (
				stream.getAudioTracks().length !== 1 ||
				stream.getAudioTracks()[0].getSettings().deviceId !== mic.deviceId ||
				stream.getVideoTracks()[0].getSettings().deviceId !== cam.deviceId
			)
				throw new Error('wrong tracks');
			const video = document.querySelector('video');
			video.srcObject = stream;
			const reader = new MediaStreamTrackProcessor({
				track: stream.getAudioTracks()[0],
			}).readable.getReader();
			window.silent = 0;
			window.audible = 0;
			async function listen() {
				for (;;) {
					// oxlint-disable-next-line no-await-in-loop
					const { value, done } = await reader.read();
					if (done) return;
					const samples = new Float32Array(value.numberOfFrames);
					value.copyTo(samples, { planeIndex: 0, format: 'f32-planar' });
					value.close();
					if (samples.some((x) => Math.abs(x) > 0.003)) {
						window.silent = 0;
						window.audible++;
					} else window.silent++;
				}
			}
			void listen();

			const canvas = document.createElement('canvas');
			canvas.width = 80;
			canvas.height = 45;
			const ctx = canvas.getContext('2d', { willReadFrequently: true });
			const total = () =>
				ctx
					.getImageData(0, 0, 80, 45)
					.data.reduce((a, v, i) => a + (i % 4 !== 3 ? v : 0), 0);
			// Brave adds noise even when reading a completely black canvas.
			ctx.fillStyle = 'black';
			ctx.fillRect(0, 0, 80, 45);
			const black = total();
			window.brightness = () => {
				if (!video.videoWidth) return Number.NaN;
				ctx.drawImage(video, 0, 0, 80, 45);
				return total() - black;
			};
		});
	const live = () => meet.waitForFunction(() => window.brightness() > 20000);
	const black = () =>
		meet.waitForFunction(() => Math.abs(window.brightness()) < 100);
	const toggleMic = () =>
		viewer.evaluate(() => document.getElementById('mic-btn').click());
	await start();
	await live();
	// Change quality without replacing the Meet track or reloading the page.
	for (const height of [480, 1080, 720]) {
		// oxlint-disable-next-line no-await-in-loop
		await viewer.evaluate((h) => {
			const quality = document.getElementById('cam-quality');
			quality.value = String(h);
			quality.dispatchEvent(new Event('change'));
		}, height);
		// oxlint-disable-next-line no-await-in-loop
		await meet.waitForFunction(
			(h) =>
				document.querySelector('video').videoHeight === h &&
				window.brightness() > 20000,
			height
		);
	}
	console.log('Live 480p, 1080p and 720p camera switching passed');
	await meet.waitForFunction(() => window.silent > 5);
	await toggleMic();
	await meet.waitForFunction(() => window.audible > 3);
	await viewer.waitForFunction(
		() => window.voxlStats.voiceReady && window.voxlStats.voiceRtt != null
	);
	await viewer.waitForFunction(() => window.voxlStats.cameraReady);
	console.log('Dedicated voice and camera sockets and voice RTT passed');
	await worker.evaluate(async () => {
		const paths = ['/voice', '/camera'];
		const old = paths.map((path) => self.sockets.get(path));
		for (const socket of old) socket.close();
		const deadline = performance.now() + 9000;
		while (
			!paths.every((path, i) => {
				const socket = self.sockets.get(path);
				return (
					socket && socket !== old[i] && socket.readyState === WebSocket.OPEN
				);
			})
		) {
			if (performance.now() > deadline)
				throw new Error('Media sockets did not reconnect');
			// oxlint-disable-next-line no-await-in-loop
			await new Promise((resolve) => setTimeout(resolve, 100));
		}
	});
	// Wait for a new stats sample after the new handshakes. A frozen last
	// camera frame or an old voiceReady flag cannot satisfy this test.
	await viewer.evaluate(() => {
		window.voxlStats = {};
	});
	await viewer.waitForFunction(
		() =>
			window.voxlStats.voiceReady &&
			window.voxlStats.voiceRtt != null &&
			window.voxlStats.cameraReady
	);
	const resumed = await meet.evaluate(() => ({
		audible: window.audible,
		frames: document.querySelector('video').getVideoPlaybackQuality()
			.totalVideoFrames,
	}));
	await meet.waitForFunction(
		(prev) =>
			window.audible > prev.audible &&
			document.querySelector('video').getVideoPlaybackQuality()
				.totalVideoFrames >
				prev.frames + 2,
		resumed
	);
	await live();
	console.log('Voice and camera recovered without restarting sharing');
	// Optional sustained test with fake microphone pulses and a live camera.
	if (process.env.VOXL_SOAK) {
		let maxRtt = 0;
		for (const height of [1080, 480, 720]) {
			// oxlint-disable-next-line no-await-in-loop
			await viewer.evaluate((h) => {
				const q = document.querySelector('#cam-quality');
				q.value = String(h);
				q.dispatchEvent(new Event('change'));
			}, height);
			for (let i = 0; i < 5; i++) {
				// oxlint-disable-next-line no-await-in-loop
				const before = await meet.evaluate(() => window.audible);
				// oxlint-disable-next-line no-await-in-loop
				await viewer.waitForTimeout(2000);
				// oxlint-disable-next-line no-await-in-loop
				const stats = await viewer.evaluate(() => window.voxlStats);
				assert.ok(stats.voiceReady && stats.voiceRtt != null);
				maxRtt = Math.max(maxRtt, stats.voiceRtt);
				assert.ok(
					// oxlint-disable-next-line no-await-in-loop
					await meet.evaluate((n) => window.audible > n, before),
					'Audio stopped during camera streaming'
				);
			}
			// oxlint-disable-next-line no-await-in-loop
			await live();
		}
		console.log(
			'30 s of voice with live camera passed. Highest sampled local voice RTT',
			maxRtt,
			'ms'
		);
		// Shift both running paths, after capture timestamps are assigned.
		// Exercise the real host clock, ACKs, keyframe requests and decoder
		// together. The original failure never recovered without a toggle.
		await worker.evaluate(() => {
			for (const path of ['/voice', '/camera']) {
				const socket = self.sockets.get(path);
				const send = socket.send.bind(socket);
				socket.send = (packet) => {
					setTimeout(() => {
						if (socket.readyState === WebSocket.OPEN) send(packet);
					}, 250);
				};
			}
		});
		await viewer.waitForFunction(() => window.voxlStats.voiceRtt >= 240);
		await viewer.waitForTimeout(3000);
		const progress = () =>
			meet.evaluate(() => ({
				frames: document.querySelector('video').getVideoPlaybackQuality()
					.totalVideoFrames,
				audible: window.audible,
				time: performance.now(),
			}));
		const before = await progress();
		await viewer.waitForTimeout(3000);
		const after = await progress();
		const stats = await viewer.evaluate(() => window.voxlStats);
		const fps =
			((after.frames - before.frames) * 1000) / (after.time - before.time);
		assert.ok(stats.cameraReady && stats.voiceReady && stats.voiceRtt >= 240);
		assert.ok(after.audible > before.audible, 'Voice did not recover');
		assert.ok(fps >= 10, 'Camera remained stalled at ' + fps + ' fps');
		console.log(
			'Voice and video recovered after +250 ms, measured FPS',
			fps.toFixed(1)
		);
	}
	await viewer.waitForFunction(() =>
		document.getElementById('mic-state').textContent.includes('In use')
	);
	await toggleMic();
	await meet.waitForFunction(() => window.silent > 8);
	await live();
	await toggleMic();
	await click();
	await black();
	await click();
	await live();
	await meet.evaluate(() => {
		const stream = document.querySelector('video').srcObject;
		window.extra = stream.getVideoTracks()[0].clone();
		stream.getTracks().forEach((t) => t.stop());
	});
	await viewer.waitForFunction(() =>
		document.getElementById('cam-btn').title.includes('an app')
	);
	await meet.evaluate(() => window.extra.stop());
	await viewer.waitForFunction(() =>
		document.getElementById('cam-btn').title.includes('no app')
	);
	// Outlast both the server idle timeout and the viewer ACK watchdog.
	await worker.evaluate(() => {
		self.idleCamera = self.sockets.get('/camera');
	});
	await viewer.waitForTimeout(4700);
	await start();
	await live();
	await viewer.waitForTimeout(800);
	assert.ok(
		await worker.evaluate(
			() =>
				self.idleCamera === self.sockets.get('/camera') &&
				self.idleCamera.readyState === WebSocket.OPEN
		)
	);
	console.log('Idle camera resumed on the same dedicated socket');
	await meet.waitForFunction(() => window.audible > 3);
	// Keep capturing while Meet's main thread is stalled. On recovery,
	// discard the old burst and continue receiving real audio and video.
	await meet.evaluate(() => {
		const end = performance.now() + 450;
		while (performance.now() < end) {
			/* simulate a busy tab */
		}
		window.audible = 0;
	});
	await meet.waitForFunction(() => window.audible > 8);
	await live();
	await viewer.close();
	await black();
	await meet.waitForFunction(() => window.silent > 8);
	console.log('Voxl Microphone signal, mute, resume and disconnect passed');
	console.log('Voxl Camera smoke test passed');
} finally {
	await context?.close();
	app?.kill();
	rmSync(root, { recursive: true, force: true });
}
