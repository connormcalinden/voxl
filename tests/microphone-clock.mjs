// Exercise the real extension with the worker and page clocks under test control.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const source = new URL('../web/camera-extension/camera.js', import.meta.url);
let now = 1000;
const messages = [];
const output = [];
const writer = {
	desiredSize: 1,
	async write(audio) {
		output.push(audio.timestamp);
	},
	async close() {},
};
const devices = { enumerateDevices: async () => [], getUserMedia() {} };
const origin = 'https://meet.google.com';
const window = {
	VideoDecoder: true,
	MediaStreamTrackGenerator: class {
		writable = { getWriter: () => writer };
		clone() {
			return {
				readyState: 'live',
				stop() {},
				clone() {},
				addEventListener() {},
			};
		}
		stop() {}
	},
	AudioData: class {
		constructor({ timestamp }) {
			this.timestamp = timestamp;
		}
		close() {}
	},
	addEventListener(type, handler) {
		if (type === 'message') messages.push(handler);
	},
	postMessage() {},
};
runInNewContext(readFileSync(source, 'utf8'), {
	...window,
	window,
	location: { origin },
	navigator: { mediaDevices: devices },
	document: { createElement: () => ({ getContext() {} }) },
	HTMLCanvasElement: { prototype: { captureStream() {} } },
	MediaStream: class {
		addTrack(track) {
			this.track = track;
		}
	},
	atob,
	Date: { now: () => now + 100000 },
	performance: { now: () => now },
	setInterval() {},
	clearInterval() {},
});
const mic = (await devices.enumerateDevices()).find(
	(d) => d.kind === 'audioinput'
);
const stream = await devices.getUserMedia({
	audio: { deviceId: mic.deviceId },
});
function deliver(at) {
	const data = { voxlMicFrame: 'A'.repeat(2560), voxlReceived: at + 100000 };
	for (const handler of messages) handler({ source: window, origin, data });
}
deliver(1000);
// After 200 ms the first three packets are stale. The remaining seven are
// still within budget, including the freshest speech at the end of the burst.
now = 1200;
for (let at = 1020; at <= now; at += 20) deliver(at);
assert.deepEqual(
	output,
	[1000, 1080, 1100, 1120, 1140, 1160, 1180, 1200].map((v) => v * 1000)
);
now = 1220;
deliver(now);
assert.equal(output.at(-1), 1220000);
// Duplicates cannot run the track clock more than 60 ms ahead.
for (let i = 0; i < 10; i++) deliver(now);
assert.equal(output.length, 12);
assert.equal(output.at(-1), 1280000);
now = 1500;
writer.desiredSize = 0;
deliver(now);
assert.equal(output.length, 12);
writer.desiredSize = 1;
deliver(now);
assert.equal(output.at(-1), 1500000);
stream.track.stop();
now += 20;
deliver(now);
assert.equal(output.length, 13);
console.log(
	'Microphone burst recovery, stale cut-off, lead limit and stop passed'
);
