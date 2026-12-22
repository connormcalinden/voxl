// The viewer's side of exact text (web/src/exact.ts): run the bundled worker with a simulated
// socket and canvas. Patches are decoded in any order, and must never cover a block that was
// cleared after they were sent.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { runInNewContext } from 'node:vm';

const bundle = execFileSync(
	process.env.ESBUILD || 'esbuild',
	['web/src/worker.ts', '--bundle', '--target=es2022', '--minify'],
	{ encoding: 'utf8' }
);
const [W, H, COLS] = [100, 40, 7];
let socket, fromPage;
const sent = [];
const decodes = [];
/** What the canvas shows of each block: the patch it is from. */
const shown = new Map();
const each = (x, y, w, h, f) => {
	for (let r = y / 16; r < (y + h) / 16; r++)
		for (let c = x / 16; c < (x + w) / 16; c++) f(r * COLS + c, c, r);
};
const layer = {
	canvas: { width: 0, height: 0 },
	clearRect: (x, y, w, h) =>
		each(x, y, w, Math.ceil(h / 16) * 16, (i) => shown.delete(i)),
	drawImage: (image, sx, sy, sw, sh, x, y, w, h) => {
		assert.deepEqual([sw, sh, h], [w, h, 16]);
		// The part of the patch has to land where it is on the screen.
		assert.deepEqual([x - sx, y - sy], image.at);
		each(x, y, w, h, (i) => shown.set(i, image.name));
	},
};
class Socket extends EventTarget {
	static OPEN = 1;
	readyState = 1;
	constructor() {
		super();
		socket = this;
	}
	send(d) {
		sent.push(d);
	}
	close() {}
}
runInNewContext(bundle, {
	self: {
		location: { search: '' },
		addEventListener: (type, f) => {
			if (type === 'message') fromPage = f;
		},
		postMessage: () => {},
	},
	navigator: { platform: 'MacIntel', userAgent: '' },
	WebSocket: Socket,
	Blob,
	createImageBitmap: (blob) =>
		new Promise((done, fail) => decodes.push({ blob, done, fail })),
	performance: { now: () => 1, timeOrigin: 0 },
	setInterval: () => {},
	setTimeout: () => {},
	clearTimeout: () => {},
});
const page = (data) => fromPage({ data });
const receive = (data) =>
	socket.dispatchEvent(new MessageEvent('message', { data }));
const u16 = (v) => [v >> 8, v & 255];
const u32 = (v) => [...u16(v >>> 16), ...u16(v & 65535)];
const clear = (...runs) => {
	const m = [6, 0];
	for (const [at, n] of runs) m.push(...u32(at), ...u16(n));
	receive(new Uint8Array(m).buffer);
};
let id = 0;
/** A patch of `cols` x `rows` blocks at column `c`, row `r`, of which `mask` count. */
function patch(name, c, r, cols, rows, mask) {
	const bits = new Uint8Array(Math.ceil((cols * rows) / 8));
	mask.forEach((on, i) => (bits[i >> 3] |= on << (i & 7)));
	const head = [7, 0, ...u32(++id), ...[c, r, cols, rows].flatMap(u16)];
	receive(new Uint8Array([...head, ...bits, 80, 78, 71]).buffer);
	const d = decodes.pop();
	return async (ok = true) => {
		assert.equal(await d.blob.text(), 'PNG');
		if (ok) d.done({ name, at: [c * 16, r * 16], close: () => {} });
		else d.fail(new Error('not a picture'));
		await new Promise((next) => setTimeout(next));
	};
}
const shows = (want) => assert.deepEqual(Object.fromEntries(shown), want);

page({
	t: 'init',
	url: 'ws://localhost/ws',
	canvas: { getContext: () => ({}) },
	exact: { getContext: () => layer },
	presentToMain: false,
});
socket.dispatchEvent(new Event('open'));
assert.ok(sent.includes('px,1'));
const hello = () => receive(JSON.stringify({ t: 'hello', w: W, h: H }));
hello();
assert.deepEqual([layer.canvas.width, layer.canvas.height], [W, H]);

// Only the blocks of the mask, and each acknowledged as a frame is.
await patch('a', 1, 0, 3, 2, [1, 1, 0, 0, 1, 1])();
shows({ 1: 'a', 2: 'a', 9: 'a', 10: 'a' });
assert.deepEqual(sent.slice(-2), ['g,1', 'a,1']);

// Cleared while it was being decoded: that block stays with the video.
const b = patch('b', 0, 0, 7, 1, [1, 1, 1, 1, 1, 1, 1]);
clear([1, 2], [9, 1]);
shows({ 10: 'a' });
await b();
shows({ 0: 'b', 3: 'b', 4: 'b', 5: 'b', 6: 'b', 10: 'a' });

// Decoded in the wrong order around a clear: the newer one stays.
const old = patch('old', 1, 0, 1, 1, [1]);
clear([1, 1]);
const now = patch('new', 1, 0, 1, 1, [1]);
await now();
await old();
assert.equal(shown.get(1), 'new');

// A run that goes on in the next row, and everything.
clear([5, 6]);
shows({ 0: 'b', 1: 'new', 3: 'b', 4: 'b' });
const late = patch('late', 0, 1, 2, 1, [1, 1]);
clear();
await late();
shows({});

// One that can't be decoded leaves the video. A new size or a hidden page starts over.
await patch('bad', 0, 0, 1, 1, [1])(false);
shows({});
const before = patch('before', 0, 0, 1, 1, [1]);
hello();
await before();
shows({});
await patch('c', 0, 0, 1, 1, [1])();
shows({ 0: 'c' });
page({ t: 'video', on: false });
shows({});
console.log(
	'Exact text: masks, late decodes, clears, resizes and hidden pages passed'
);
