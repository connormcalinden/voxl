// Main thread: layout, input capture, cursor, clipboard, files, microphone and audio.
// Video decode/paint and the socket live in the worker (worker.ts).
import type { FromWorker, Hello, ToWorker } from '../protocol';
import type { App } from './app';
import { el } from './app';
import { createAudio } from './audio';
import { createCamera } from './camera';
import { createClipboard } from './clipboard';
import { createCursor } from './cursor';
import { createDiagnostics } from './diagnostics';
import { createFiles } from './files';
import { createFrameRate } from './framerate';
import { setupKeyboard } from './keyboard';
import { createMic } from './mic';
import { setupPointer } from './pointer';
import { createResize } from './resize';
import { createSettings } from './settings';
import { setupToolbar } from './toolbar';
import { setupTouchKeyboard } from './touch-keyboard';
import { createVideo } from './video';
import { createVirtual } from './virtual';
import { createZoom } from './zoom';

/**
 * Commands a read-only viewer sends: acks, video and audio on/off, its frame rate,
 * keyframe requests and ping replies. Anything else would act on the desktop (input, clipboard,
 * microphone, camera, resizing). The server accepts only these from read-only viewers too
 * (READ_ONLY_COMMANDS in server.rs), so a page that ignores the hello flag cannot
 * drive the desktop either; this keeps it from sending what would be dropped.
 */
const READ_ONLY_COMMANDS = new Set([
	'a',
	'g',
	'v',
	'au',
	'fr',
	'kf',
	'po',
	'px',
]);

function blocksInput(app: App, command: string): boolean {
	return (
		(app.readOnly || !app.desk.w) &&
		!READ_ONLY_COMMANDS.has(command.split(',')[0])
	);
}

function main() {
	const canvas = el<HTMLCanvasElement>('screen');
	const statusEl = el('status');
	const params = new URLSearchParams(location.search);
	window.fps = 0;
	window.voxlStats = {};

	// Browsers only offer WebCodecs on HTTPS pages and localhost, so a page opened over
	// plain HTTP from another machine can't decode the stream whatever the browser.
	if (!window.isSecureContext) {
		statusEl.textContent =
			'voxl needs HTTPS or localhost: browsers only decode video on secure pages. Serve it over HTTPS, or forward the port and open localhost.';
		return;
	}
	if (!('VideoDecoder' in window) || !canvas.transferControlToOffscreen) {
		statusEl.textContent =
			'This browser lacks WebCodecs/OffscreenCanvas support.';
		return;
	}

	const wsUrl = new URL('ws', location.href);
	wsUrl.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
	wsUrl.search = location.search;
	const worker = new Worker('worker.js' + location.search);
	const post = (m: ToWorker, transfer: Transferable[] = []) =>
		worker.postMessage(m, transfer);
	const app: App = {
		worker,
		post,
		send: (d) => {
			if (!blocksInput(app, d)) post({ t: 'send', d });
		},
		sendBin: (type, bytes) => {
			// The server drops every binary message from read-only viewers.
			if (app.readOnly || !app.desk.w) return;
			const msg = new Uint8Array(bytes.byteLength + 1);
			msg[0] = type;
			msg.set(bytes, 1);
			post(
				{
					t: 'sendBin',
					d: msg.buffer,
					at: performance.timeOrigin + performance.now(),
				},
				[msg.buffer]
			);
		},
		sendMedia: (buf, head) => {
			if (app.readOnly || !app.desk.w) return;
			post(
				{
					t: 'sendBin',
					d: buf,
					head,
					at: performance.timeOrigin + performance.now(),
				},
				[buf]
			);
		},
		surface: el('surface'),
		kbd: el<HTMLTextAreaElement>('kbd'),
		tools: el('tools'),
		isMac: /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent),
		// Some Android browsers report a fine primary pointer.
		isTouch:
			matchMedia('(pointer: coarse)').matches ||
			(navigator.maxTouchPoints > 0 && matchMedia('(hover: none)').matches),
		remoteMac: false,
		readOnly: false,
		inIframe: window !== window.top,
		desk: { w: 0, h: 0 },
		view: { scale: 1 },
	};

	const cursor = createCursor(app);
	let invalidatePointer: (() => void) | undefined;
	const zoom = createZoom(app, () => invalidatePointer?.());
	const useVideo =
		params.get('present') !== 'canvas' &&
		typeof MediaStreamTrackGenerator !== 'undefined';
	const video = createVideo(app, canvas, useVideo, () => {
		cursor.apply();
		zoom.fit();
		invalidatePointer?.();
	});
	const clipboard = createClipboard(app);
	const audio = createAudio(app);
	// Browsers only allow audio and clipboard writes after a user gesture.
	const onInteract = () => {
		audio.start();
		clipboard.flush();
	};
	const keyboard = setupKeyboard(app, clipboard, onInteract);
	const touchKeyboard = app.isTouch
		? setupTouchKeyboard(app, keyboard, () => invalidatePointer?.())
		: undefined;
	const pointer = setupPointer(
		app,
		zoom,
		onInteract,
		keyboard.releaseAll,
		touchKeyboard
	);
	invalidatePointer = pointer.invalidateRect;
	function release() {
		pointer.reset();
		keyboard.releaseAll();
	}
	window.addEventListener('blur', release);
	let displays: Hello['displays'];
	const virtual = createVirtual(app, () => {
		updateDisplays(displays);
		resize.send();
	});
	const updateDisplays = setupToolbar(
		app,
		virtual,
		video.layout,
		pointer.setTrackpad
	);
	const files = createFiles(app);
	const mic = createMic(app);
	const camera = createCamera(app);
	// A display made for a window, whoever's it is, has the size that viewer gave it.
	const resize = createResize(
		app,
		() => virtual.wanted || !!displays?.virtual?.on
	);
	const frameRate = createFrameRate(app);
	const settings = createSettings(app, camera.device, mic, release);
	const diagnostics = createDiagnostics(app);
	mic.setup(false);
	camera.setup(null);
	window.addEventListener('pagehide', () => {
		release();
		mic.stop();
		camera.device.stop();
	});
	let reconnecting = false;

	const offscreen = canvas.transferControlToOffscreen();
	const exact = el<HTMLCanvasElement>('exact').transferControlToOffscreen();
	post(
		{
			t: 'init',
			canvas: offscreen,
			exact,
			url: wsUrl.href,
			presentToMain: useVideo,
		},
		[offscreen, exact]
	);

	// Stop video when nobody can see it.
	let videoOn: boolean | null = null;
	function updateVisibility(force = false) {
		const on =
			!document.hidden && window.innerWidth > 0 && window.innerHeight > 0;
		if (on !== videoOn || force) {
			videoOn = on;
			post({ t: 'video', on });
		}
	}
	document.addEventListener('visibilitychange', () => {
		updateVisibility();
		if (document.hidden) release();
	});
	window.addEventListener('resize', () => {
		video.layout();
		updateVisibility();
	});
	updateVisibility();

	worker.addEventListener('message', (e: MessageEvent<FromWorker>) => {
		const m = e.data;
		switch (m.t) {
			case 'hello':
				app.desk.w = m.w;
				app.desk.h = m.h;
				app.remoteMac = m.os === 'macos';
				app.readOnly = !!m.readOnly;
				app.tools.classList.toggle('read-only', app.readOnly);
				video.build(m.stripes && m.stripes.length ? m.stripes : [[0, m.h]]);
				video.layout();
				files.setup(m.files);
				mic.setup(!!m.mic && !app.readOnly);
				camera.setup(m.camera && !app.readOnly ? m.camera : null);
				displays = m.displays;
				virtual.hello(m);
				updateDisplays(displays);
				touchKeyboard?.update();
				resize.setup(app.readOnly ? undefined : m.resize);
				frameRate.setup(m.maxFrameRate);
				settings.connected(m);
				if (reconnecting) {
					release();
					reconnecting = false;
				}
				statusEl.style.display = 'none';
				break;
			case 'status':
				diagnostics.status(m.s);
				if (m.s === 'closed') {
					reconnecting = true;
					app.desk.w = app.desk.h = 0;
					release();
					touchKeyboard?.update();
					cursor.reset();
					clipboard.desktopChanged();
					settings.disconnected();
					mic.setup(false);
					camera.setup(null);
					resize.setup(undefined);
					virtual.disconnected();
					frameRate.setup(undefined);
					statusEl.style.display = '';
					statusEl.textContent = 'Reconnecting…';
				}
				if (m.s === 'open') updateVisibility(true);
				break;
			case 'cursor':
				cursor.set(m.buf);
				break;
			case 'clip':
				clipboard.onRemoteText(m.d);
				break;
			case 'clipImage':
				clipboard.onRemoteImage(m.buf);
				break;
			case 'clipTaken':
				clipboard.desktopChanged();
				break;
			case 'clipRich':
				clipboard.onRemoteRich(m.buf);
				break;
			case 'mic':
				if (!m.on && mic.live) mic.stop();
				break;
			case 'cam':
				camera.onServer(m.on, !!m.want);
				break;
			case 'cameraRate':
				camera.rate(m.factor);
				break;
			case 'vdisp':
				virtual.failed(m.error);
				break;
			case 'camkf':
				camera.keyframe();
				break;
			case 'stats':
				window.fps = Math.round(m.fps);
				window.voxlStats = m;
				settings.stats(m);
				diagnostics.stats(m);
				break;
			case 'canvas':
				video.showCanvas();
				break;
			case 'log':
				console.warn('[voxl]', m.s);
				diagnostics.note(m.s);
				break;
		}
	});

	// Autoplay may be allowed (iframe allow="autoplay"); try right away.
	audio.start();
}

main();
