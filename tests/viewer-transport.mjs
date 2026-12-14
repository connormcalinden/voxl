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
		static OPEN = 1;
		readyState = 1;
		constructor() {
			super();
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
			addEventListener: (_, listener) => {
				fromPage = listener;
			},
			postMessage: (m) => received.push(m),
		},
		WebSocket: Socket,
		performance: { now: () => now },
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
	socket.close();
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
}
