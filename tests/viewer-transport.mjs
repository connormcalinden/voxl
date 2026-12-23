// Run the bundled worker with a simulated socket and clock. A real socket
// test in server.rs covers the other end, including timeout cleanup.
import assert from 'node:assert/strict';
import { runInNewContext } from 'node:vm';
import { execFileSync } from 'node:child_process';

const bundle = execFileSync(
	process.env.ESBUILD || 'esbuild',
	['web/src/worker.ts', '--bundle', '--target=es2022', '--minify'],
	{ encoding: 'utf8' }
);
testTransport();

function testTransport() {
	let now = 0;
	let socket, tick, retry, fromPage;
	const sent = [];
	const received = [];
	const delays = [];
	class Socket extends EventTarget {
		bufferedAmount = 0;
		static OPEN = 1;
		readyState = 1;
		constructor(url) {
			super();
			this.url = url;
			socket = this;
		}
		send(data) {
			sent.push(data);
		}
		receive(data) {
			this.dispatchEvent(new MessageEvent('message', { data }));
		}
		close() {
			this.dispatchEvent(new Event('close'));
		}
	}
	runInNewContext(bundle, {
		self: {
			location: { search: '' },
			addEventListener: (type, listener) => {
				if (type === 'message') fromPage = listener;
			},
			postMessage: (m) => received.push(m),
		},
		WebSocket: Socket,
		URL,
		performance: { now: () => now, timeOrigin: 0 },
		setInterval: (fn) => {
			tick = fn;
		},
		setTimeout: (fn, delay) => {
			retry = fn;
			delays.push(delay);
		},
		clearTimeout: () => {},
	});
	fromPage({
		data: {
			t: 'init',
			url: 'ws://localhost/ws',
			canvas: { getContext: () => ({}) },
		},
	});
	const hello = JSON.stringify({
		t: 'hello',
		w: 100,
		h: 100,
		clipChunks: true,
	});
	socket.receive(hello);
	// The encoder can change mid-session. Older hosts leave it out of the ping.
	const encoder = (ping) => {
		socket.receive(JSON.stringify({ t: 'ping', s: 1, ...ping }));
		tick();
		return received.at(-1).encoder;
	};
	for (const name of ['VideoToolbox (hardware)', 'x264 (software)'])
		assert.equal(encoder({ encoder: name }), name);
	assert.equal(encoder({}), null);
	assert.equal(encoder({ encoder: null }), null);
	// Even a megabyte of desktop backlog must not queue new voice frames.
	const desktop = socket;
	const command = (d) => fromPage({ data: { t: 'send', d } });
	const packet = (type, at = now) =>
		fromPage({
			data: { t: 'sendBin', at, d: new Uint8Array([type, 1, 2]).buffer },
		});
	command('ca,1');
	command('mi,1');
	desktop.receive(JSON.stringify({ t: 'voice', key: 'ticket' }));
	const voice = socket;
	assert.equal(voice.url, 'ws://localhost/voice');
	voice.dispatchEvent(new Event('open'));
	assert.equal(sent.pop(), 'ticket');
	voice.receive('ready');
	const voiceFrames = [];
	voice.send = (d) => voiceFrames.push(d);
	desktop.bufferedAmount = 1024 * 1024;
	const count = sent.length;
	for (let i = 0; i < 250; i++) {
		packet(0x14);
		packet(0x12);
		voice.receive(now + ',0');
		now += 20;
	}
	assert.equal(sent.length, count);
	assert.equal(voiceFrames.length, 250);
	assert.ok(voiceFrames.every((b) => b[4] === 0x12));
	assert.ok(received.some((m) => m.t === 'cameraRate' && m.factor < 1));
	packet(0x12, now - 500);
	voice.bufferedAmount = 4096;
	packet(0x12);
	assert.equal(voiceFrames.length, 250);
	desktop.bufferedAmount = 0;
	voice.close();
	packet(0x12);
	assert.equal(new Uint8Array(sent.at(-1))[0], 0x12);
	sent.pop();
	command('mi,0');
	packet(0x12);
	assert.equal(sent.at(-1), 'mi,0');
	socket = desktop;
	console.log(
		'Dedicated speech, backpressure, adaptive camera, fallback and mute passed'
	);
	// A host with renewable grants. Lost sockets must request new credentials
	// over the existing connection without reasserting ownership or resetting
	// either device. Keep using the desktop while a retry is in progress.
	desktop.receive(JSON.stringify({ ...JSON.parse(hello), mediaUplinks: true }));
	const renewal = (t, key) => {
		desktop.receive(JSON.stringify({ t, key }));
		const link = socket;
		const frames = [];
		link.send = (d) => frames.push(d);
		link.dispatchEvent(new Event('open'));
		assert.deepEqual(frames.splice(0), [key]);
		return { link, frames };
	};
	const issued = (text) => sent.filter((s) => s === text).length;
	const requests = () => received.filter((m) => m.t === 'camkf').length;
	const video = (key) =>
		fromPage({
			data: {
				t: 'sendBin',
				at: now,
				d: new Uint8Array([0x14, key, 0, 0, 0, 1, 42]).buffer,
			},
		});
	command('mi,1');
	command('ca,1');
	const camera = renewal('webcam', 'camera-a');
	const mic = renewal('voice', 'voice-a');
	assert.equal(camera.link.url, 'ws://localhost/camera');
	camera.link.receive('ready');
	mic.link.receive('ready');
	desktop.bufferedAmount = 1 << 20;
	video(0);
	video(1);
	packet(0x12);
	assert.equal(camera.frames.length, 1);
	assert.equal(camera.frames[0][4], 0x14);
	assert.equal(camera.frames[0][5], 1);
	assert.equal(mic.frames.length, 1);
	assert.equal(mic.frames[0][4], 0x12);
	camera.link.receive(now + ',0');
	mic.link.receive(now + ',0');
	tick();
	assert.equal(received.at(-1).cameraReady, true);
	now += 510;
	const before = requests();
	camera.link.bufferedAmount = 50000;
	video(0);
	camera.link.bufferedAmount = 0;
	for (let i = 0; i < 4; i++) {
		now += 33;
		video(0);
	}
	assert.equal(requests(), before + 1);
	assert.equal(camera.frames.length, 1);
	video(1);
	assert.equal(camera.frames.length, 2);
	now += 500;
	camera.link.receive(now + ',1');
	assert.equal(requests(), before + 2);
	video(0);
	assert.equal(camera.frames.length, 2);
	video(1);
	assert.equal(camera.frames.length, 3);
	desktop.bufferedAmount = 0;
	// Neither an ACKed mic nor a partial batch of camera frames owes
	// a reply. A pause in capture must not close either socket.
	now += 1600;
	video(0);
	packet(0x12);
	assert.equal(camera.frames.length, 4);
	assert.equal(mic.frames.length, 2);
	assert.equal(requests(), before + 2);
	// Continue until both streams owe a reply for their sixth packet.
	for (let i = 0; i < 4; i++) {
		now += 20;
		if (i >= 2) video(0);
		packet(0x12);
	}
	assert.equal(camera.frames.length, 6);
	assert.equal(mic.frames.length, 6);
	now += 1510;
	packet(0x12);
	assert.equal(new Uint8Array(sent.at(-1))[0], 0x16);
	assert.equal(new Uint8Array(sent.at(-1))[5], 0x12);
	video(0);
	video(1);
	assert.equal(new Uint8Array(sent.at(-1))[5], 0x14);
	assert.equal(issued('vr'), 0);
	assert.equal(issued('cr'), 0);
	now += 500;
	packet(0x12);
	video(1);
	assert.equal(issued('vr'), 1);
	assert.equal(issued('cr'), 1);
	const cam2 = renewal('webcam', 'camera-b');
	const mic2 = renewal('voice', 'voice-b');
	cam2.link.receive('ready');
	mic2.link.receive('ready');
	mic.link.receive('ready');
	camera.link.close();
	video(0);
	assert.equal(cam2.frames.length, 0);
	video(1);
	packet(0x12);
	assert.equal(cam2.frames.length, 1);
	assert.equal(mic2.frames.length, 1);
	assert.equal(camera.frames.length, 6);
	assert.equal(mic.frames.length, 6);
	// No retry loop when the route is missing, slow or unavailable. A
	// successful handshake without any packet ACKs still backs off.
	mic2.link.close();
	now += 500;
	packet(0x12);
	assert.equal(issued('vr'), 1);
	now += 500;
	packet(0x12);
	assert.equal(issued('vr'), 2);
	const pending = renewal('voice', 'voice-c');
	now += 4001;
	packet(0x12);
	pending.link.receive('ready');
	now += 1999;
	packet(0x12);
	assert.equal(issued('vr'), 2);
	// Takeover or mute cancels pending retries. Late grants cannot reopen
	// either sensor, even when more stale capture callbacks arrive.
	desktop.receive('{"t":"cam","on":false}');
	command('mi,0');
	const stopped = sent.length;
	now += 30000;
	packet(0x12);
	video(1);
	desktop.receive('{"t":"webcam","key":"old"}');
	desktop.receive('{"t":"voice","key":"old"}');
	assert.equal(socket, pending.link);
	assert.equal(sent.length, stopped);
	assert.equal(issued('mi,1'), 2);
	assert.equal(issued('ca,1'), 2);
	assert.equal(issued('cr'), 1);
	assert.equal(issued('vr'), 2);
	assert.deepEqual(delays, []);
	socket = desktop;
	socket.receive(hello);
	sent.splice(0, sent.length - 1);
	console.log(
		'Voice and camera recovery, muted retries, pacing and keyframes passed'
	);
	const upload = new Uint8Array(8 * 1024 * 1024 + 12);
	upload[0] = 0x11;
	for (let i = 1; i < upload.length; i++) upload[i] = i % 251;
	fromPage({ data: { t: 'sendBin', d: upload.buffer } });
	const parts = sent.filter((m) => typeof m !== 'string');
	assert.equal(parts.length, 129);
	// Return the same image at roughly 5 Mbps. Each complete part proves
	// progress and should be acknowledged even though pings are queued.
	for (const [i, part] of parts.entries()) {
		const last = i === parts.length - 1;
		assert.equal(part[0], last ? 0x11 : 0x15);
		part[0] = last ? 0x04 : 0x05;
		now += 105;
		socket.receive(part.buffer);
		tick();
	}
	assert.deepEqual(delays, []);
	assert.equal(sent.filter((m) => m === 'cc').length, parts.length);
	const images = received.filter((m) => m.t === 'clipImage');
	assert.equal(images.length, 1);
	upload[0] = 0x04;
	assert.deepEqual(new Uint8Array(images[0].buf), upload);

	// Copied text with pictures travels the same way and keeps its own type.
	for (const [i, part] of parts.entries()) {
		part[0] = i === parts.length - 1 ? 0x08 : 0x05;
		socket.receive(part.buffer);
	}
	upload[0] = 0x08;
	const rich = received.at(-1);
	assert.equal(rich.t, 'clipRich');
	assert.deepEqual(new Uint8Array(rich.buf), upload);
	socket.receive(new Uint8Array([8, 1, 2]).buffer);
	assert.equal(received.at(-1).t, 'clipRich');
	assert.equal(received.at(-1).buf.byteLength, 3);

	// Display switch during a transfer. Refused connections retry quickly,
	// and an old socket's incomplete image cannot leak into the next one.
	socket.receive(parts[0].buffer);
	socket.receive('{"t":"close"}');
	for (let i = 0; i < 5; i++) {
		retry();
		socket.close();
	}
	assert.deepEqual(delays, [1000, 1000, 1000, 1000, 2000, 4000]);
	retry();
	socket.receive(hello);
	socket.receive(new Uint8Array([4, 17]).buffer);
	assert.deepEqual([...new Uint8Array(received.at(-1).buf)], [4, 17]);
	encoder({ encoder: 'x264 (software)' });
	socket.close();
	tick();
	assert.equal(received.at(-1).encoder, null);
	assert.equal(delays.at(-1), 1000);

	// A host without clipChunks must still get a single PNG and has a
	// longer grace period for delivering a whole image to the viewer.
	retry();
	socket.receive(JSON.stringify({ t: 'hello', w: 100, h: 100 }));
	upload[0] = 0x11;
	fromPage({ data: { t: 'sendBin', d: upload.buffer } });
	assert.equal(sent.at(-1), upload.buffer);
	const retries = delays.length;
	now += 14000;
	tick();
	assert.equal(delays.length, retries);
	console.log(
		'Slow clipboard, partial transfer cleanup and display retry timing passed'
	);

	// Start a clean session. Every 90th camera frame is a keyframe and
	// every fifth frame gets an ACK. A 120 KiB upload on a 7 Mbps path
	// adds ~132 ms even with no congestion or frame loss.
	socket.close();
	retry();
	const fresh = socket;
	fresh.receive(JSON.stringify({ ...JSON.parse(hello), mediaUplinks: true }));
	command('ca,1');
	fresh.receive('{"t":"webcam","key":"slow"}');
	const slow = socket;
	slow.dispatchEvent(new Event('open'));
	slow.receive('ready');
	const start = received.length;
	for (let i = 0; i <= 270; i++) {
		const key = i % 90 === 0;
		const frame = new Uint8Array(key ? 120 * 1024 : 1024);
		frame.set([0x14, Number(key)]);
		const at = now;
		fromPage({ data: { t: 'sendBin', at, d: frame.buffer } });
		assert.equal(sent.at(-1)[4], 0x14);
		if (i % 5 === 0) {
			now += key ? 132 : 1;
			slow.receive(at + ',0');
		}
		now = Math.max(now, at + 40);
	}
	assert.ok(!received.slice(start).some((m) => m.t === 'cameraRate'));
	fresh.receive('{"t":"cam","on":true,"want":false}');
	now += 9000;
	fresh.receive('{"t":"cam","on":true,"want":true}');
	video(1);
	assert.equal(sent.at(-1)[4], 0x14);
	// Real packet loss should still back off.
	slow.receive(now + ',1');
	assert.equal(received.at(-1).t, 'cameraRate');
	assert.equal(received.at(-1).factor, 0.65);
	// A late report for the same path change should not cause a second
	// cut while the host is still getting a replacement keyframe.
	const cut = received.length;
	now += 1100;
	video(1);
	slow.receive(now + ',2');
	assert.ok(!received.slice(cut).some((m) => m.t === 'cameraRate'));
	console.log('Slow camera keyframes, idle resume and genuine loss passed');

	// Keep voice and camera active through a lasting RTT increase.
	// Each ACK echoes the timestamp of a real packet in flight.
	command('mi,1');
	fresh.receive('{"t":"voice","key":"step"}');
	const audio = socket;
	audio.dispatchEvent(new Event('open'));
	audio.receive('ready');
	const first = received.length;
	const acks = [];
	for (let i = 0; i < 3000; i++) {
		now += 20;
		packet(0x12);
		assert.equal(sent.at(-1)[4], 0x12);
		if (i % 5 === 0) acks.push({ at: now, due: now + (i < 100 ? 20 : 270) });
		while (acks.length && acks[0].due <= now)
			audio.receive(acks.shift().at + ',0');
		if (i % 2 === 0) {
			video(i === 0 ? 1 : 0);
			assert.equal(sent.at(-1)[4], 0x14);
			if (i % 10 === 0) slow.receive(now + ',2');
		}
	}
	const changes = received.slice(first).filter((m) => m.t === 'cameraRate');
	assert.ok(changes.some((m) => m.factor < 0.65));
	assert.equal(changes.at(-1).factor, 1);
	console.log('A permanent RTT change allows camera quality to recover');
	// A write buffer wedged between ACKs still requires fallback.
	audio.receive(now + ',0');
	audio.bufferedAmount = 65536;
	packet(0x12);
	now += 1510;
	packet(0x12);
	assert.equal(sent.at(-1)[0], 0x16);
	assert.equal(sent.at(-1)[5], 0x12);

	// The last keyframe before the camera went idle never got an ACK.
	// Re-arm even if backpressure prevents sending a new frame. A slowly
	// draining upload is still making progress, a stuck one must fall back.
	command('mi,0');
	command('ca,1');
	fresh.receive('{"t":"webcam","key":"stuck"}');
	const stuck = socket;
	stuck.dispatchEvent(new Event('open'));
	stuck.receive('ready');
	video(1);
	fresh.receive('{"t":"cam","on":true,"want":false}');
	now += 6000;
	fresh.receive('{"t":"cam","on":true,"want":true}');
	const renewals = issued('cr');
	stuck.bufferedAmount = 70000;
	video(0);
	for (let i = 0; i < 3; i++) {
		now += 1000;
		stuck.bufferedAmount -= 1000;
		video(0);
	}
	tick();
	assert.equal(received.at(-1).cameraReady, true);
	now += 1510;
	video(1);
	assert.equal(sent.at(-1)[0], 0x16);
	assert.equal(sent.at(-1)[5], 0x14);
	now += 510;
	video(0);
	assert.equal(issued('cr'), renewals + 1);
	console.log('Slow progress and blocked camera recovery after idle passed');

	fresh.close();
	retry();
	const path = socket;
	path.receive(JSON.stringify({ ...JSON.parse(hello), mediaUplinks: true }));
	command('ca,1');
	command('mi,1');
	path.receive('{"t":"voice","key":"ramp"}');
	const speech = socket;
	speech.dispatchEvent(new Event('open'));
	speech.receive('ready');
	const rates = () => received.slice(mark).filter((m) => m.t === 'cameraRate');
	const mark = received.length;
	// A single large keyframe can delay an ACK. A growing FIFO adds
	// just 5 ms per ACK but is a reason to reduce the camera bitrate.
	const echo = (rtt, late = 0) => {
		const stamp = now;
		for (let j = 0; j < 5; j++) {
			packet(0x12);
			now += 20;
		}
		now = stamp + rtt;
		speech.receive(stamp + ',' + late);
	};
	for (let i = 0; i < 25; i++) echo(i === 10 ? 235 : 100);
	assert.equal(rates().length, 0);
	for (let i = 1; i <= 25; i++) echo(100 + 5 * i);
	assert.ok(rates().some((m) => m.factor < 1));
	// Sustained severe pressure pauses video, but never mutes speech.
	echo(980, 1);
	tick();
	assert.equal(received.at(-1).cameraPaused, true);
	const paused = sent.length;
	video(1);
	assert.equal(sent.length, paused);
	packet(0x12);
	assert.equal(sent.at(-1)[4], 0x12);
	// Zero-copy pre-framed media buffers (`head: 5`) write the timestamp in-place
	// without allocating a second buffer on dedicated sockets too.
	const preDed = new Uint8Array(5 + 3);
	preDed.set([0x12, 42, 99], 5);
	fromPage({ data: { t: 'sendBin', at: now, head: 5, d: preDed.buffer } });
	const dedOut = sent.at(-1);
	assert.equal(dedOut.buffer, preDed.buffer);
	assert.equal(dedOut.byteOffset, 1);
	assert.equal(dedOut.byteLength, 4 + 3);
	assert.equal(
		new DataView(dedOut.buffer, dedOut.byteOffset, 4).getUint32(0),
		Math.floor(now)
	);
	assert.equal(dedOut[4], 0x12);
	assert.equal(dedOut[5], 42);
	assert.equal(dedOut[6], 99);
	command('mi,0');
	video(1);
	assert.equal(sent.at(-1)[5], 0x14);
	// Same pre-framed buffer on the timed fallback desktop socket.
	const pre = new Uint8Array(5 + 7);
	pre.set([0x14, 1, 0, 0, 0, 9, 77], 5);
	fromPage({ data: { t: 'sendBin', at: now, head: 5, d: pre.buffer } });
	const timedOut = sent.at(-1);
	assert.equal(timedOut.buffer, pre.buffer);
	assert.equal(timedOut.byteOffset, 0);
	assert.equal(timedOut[0], 0x16);
	assert.equal(
		new DataView(timedOut.buffer, 1, 4).getUint32(0),
		Math.floor(now)
	);
	assert.equal(timedOut[5], 0x14);
	assert.equal(timedOut[11], 77);
	console.log('Isolated spike, rising voice RTT and camera pause passed');
}
