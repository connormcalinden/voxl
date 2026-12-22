// The bundled worker with a simulated socket, decoder and <video> tracks: every frame is
// shown or closed whatever order the page answers in, and nothing that fails stays black.
import assert from 'node:assert/strict';
import { runInNewContext } from 'node:vm';
import { execFileSync } from 'node:child_process';

const bundle = execFileSync(
	process.env.ESBUILD || 'esbuild',
	['web/src/worker.ts', '--bundle', '--target=es2022', '--minify'],
	{ encoding: 'utf8' }
);
const settle = () => new Promise((done) => setTimeout(done, 5));

function EncodedVideoChunk(init) {
	Object.assign(this, init);
}

function viewer({ nvidia = false } = {}) {
	let socket;
	const v = {
		now: 1000,
		pagePosts: [],
		sent: [],
		drawn: [],
		decoders: [],
		open: new Set(),
	};
	const on = {};
	class Socket extends EventTarget {
		static OPEN = 1;
		readyState = 1;
		constructor() {
			super();
			socket = this;
		}
		send(d) {
			v.sent.push(d);
		}
		close() {}
	}
	class VideoDecoder {
		state = 'configured';
		static isConfigSupported = async () => ({ supported: nvidia });
		constructor(init) {
			Object.assign(this, init);
			v.decoders.push(this);
		}
		configure(config) {
			this.kind = config.hardwareAcceleration;
		}
		decode({ timestamp, data }) {
			const frame = {
				timestamp,
				name: data[data.length - 1],
				close: () => v.open.delete(frame),
			};
			v.open.add(frame);
			this.output(frame);
		}
		fail() {
			this.state = 'closed';
			this.error(new Error('failed'));
		}
		close() {
			this.state = 'closed';
		}
	}
	runInNewContext(bundle, {
		self: {
			location: { search: '' },
			addEventListener: (type, listener) => (on[type] = listener),
			postMessage: (m) => v.pagePosts.push(m),
		},
		navigator: { platform: 'Linux x86_64', userAgent: '' },
		OffscreenCanvas: class {
			getContext = () => ({
				getExtension: (name) =>
					name.includes('info') ? { UNMASKED_RENDERER_WEBGL: 1 } : null,
				getParameter: () => 'ANGLE (NVIDIA Corporation, GeForce)',
			});
		},
		WebSocket: Socket,
		VideoDecoder,
		EncodedVideoChunk,
		performance: { now: () => v.now },
		setInterval: () => {},
		setTimeout: (retry) => (v.retry = retry),
		clearTimeout: () => {},
	});
	const message = (data) => on.message({ data });
	const receive = (data) =>
		socket.dispatchEvent(new MessageEvent('message', { data }));
	message({
		t: 'init',
		url: 'ws://localhost/ws',
		presentToMain: true,
		canvas: {
			getContext: () => ({ drawImage: (f) => v.drawn.push(f.name) }),
		},
	});
	return Object.assign(v, {
		hello: (stripes = [[0, 100]]) =>
			receive(JSON.stringify({ t: 'hello', w: 100, h: 100, stripes })),
		part(id, name, { key = true, stripe = 0, parts = 1 } = {}) {
			const b = new Uint8Array(17);
			[b[0], b[1], b[5], b[10], b[12], b[16]] = [
				1,
				+key,
				id,
				stripe,
				parts,
				name,
			];
			receive(b.buffer);
		},
		/** The page's answer to its `hello`th hello. */
		tracks(hello, n = 1, write = async () => {}) {
			const got = Array.from({ length: n }, () => []);
			const tracks = got.map((list) => ({
				getWriter: () => ({
					write: (f) => {
						list.push(f.name);
						return write(f);
					},
					close: async () => {},
				}),
				close: async () => {},
			}));
			message({ t: 'tracks', hello, tracks });
			return got;
		},
		lost: () => on.messageerror({}),
		drop: () => socket.dispatchEvent(new Event('close')),
		told: (t) => v.pagePosts.some((m) => m.t === t),
	});
}

{
	const v = viewer();
	v.hello();
	v.hello();
	v.part(1, 11);
	const old = v.tracks(1);
	assert.deepEqual(old, [[]], 'tracks for a <video> already gone get nothing');
	const [track] = v.tracks(2);
	assert.deepEqual(track, [11], 'a still picture waits for its tracks');
	await settle();
	assert.equal(v.open.size, 0);
}
{
	const v = viewer();
	v.hello([
		[0, 50],
		[50, 50],
	]);
	v.part(1, 10, { parts: 2 });
	v.part(1, 20, { parts: 2, stripe: 1 });
	v.part(2, 21, { key: false, stripe: 1 });
	assert.deepEqual(v.tracks(1, 2), [[10], [21]], 'the newest of every stripe');
	// The rest of a frame whose first part went with the old decoder.
	v.part(3, 11, { parts: 2, key: false });
	v.decoders[1].fail();
	v.part(3, 22, { parts: 2, key: false, stripe: 1 });
	v.part(4, 12, { parts: 2 });
	v.part(4, 23, { parts: 2, stripe: 1 });
	assert.ok(v.sent.includes('a,4'), 'half a frame holds nothing up');
	await settle();
	assert.equal(v.open.size, 0);
}
for (const [why, answer] of [
	['not sent', (v) => v.tracks(1, 0)],
	['not received', (v) => v.lost()],
	['refusing', (v) => v.tracks(1, 1, () => Promise.reject(new Error('no')))],
]) {
	const v = viewer();
	v.hello();
	v.part(1, 11);
	answer(v);
	// oxlint-disable-next-line no-await-in-loop
	await settle();
	assert.ok(v.told('canvas') && v.sent.includes('kf'), 'tracks ' + why);
	v.part(2, 12);
	assert.equal(v.drawn.at(-1), 12);
	assert.equal(v.open.size, 0);
}
{
	const v = viewer();
	const kind = () => v.decoders.at(-1).kind;
	let id = 0;
	const fail = (later) => {
		v.now += later;
		v.decoders.at(-1).fail();
		v.part(++id, 1);
		return kind();
	};
	v.hello();
	v.part(++id, 1);
	assert.equal(fail(0), 'no-preference', 'a glitch keeps the hardware decoder');
	assert.equal(fail(300_000), 'no-preference');
	assert.equal(fail(1000), 'prefer-software', 'two close together do not');
	v.drop();
	v.retry();
	v.hello();
	v.part(++id, 1);
	assert.equal(kind(), 'no-preference', 'a new connection tries it again');
}
{
	const v = viewer({ nvidia: true });
	v.hello();
	v.part(1, 1);
	await settle();
	v.part(2, 1);
	assert.equal(v.decoders.at(-1).kind, 'prefer-software', 'NVIDIA on Linux');
}
{
	// The first decoder fails right after the first request, then the screen goes still.
	const v = viewer();
	v.hello();
	v.part(1, 1, { key: false });
	const asked = () => v.sent.filter((m) => m === 'kf').length;
	assert.equal(asked(), 1);
	v.now += 40;
	v.part(2, 1);
	v.decoders.at(-1).fail();
	for (let id = 3; id < 6; id++) {
		v.now += 80;
		v.part(id, 1, { key: false });
	}
	assert.equal(asked(), 1, 'not more often than twice a second');
	v.now += 300;
	v.retry();
	assert.equal(asked(), 2, 'but asked for again without another frame');
	v.part(6, 7);
	assert.equal(v.decoders.at(-1).state, 'configured');
	v.retry = null;
	v.part(7, 8, { key: false });
	assert.equal(v.retry, null, 'nothing more to ask for');
}
{
	// Only the second stripe came since a reset, then the connection goes.
	const v = viewer({ nvidia: true });
	v.hello([
		[0, 50],
		[50, 50],
	]);
	v.part(1, 10, { parts: 2 });
	await settle();
	v.part(1, 20, { parts: 2, stripe: 1 });
	v.retry = null;
	v.drop();
	assert.ok(v.retry, 'it connects again');
	v.retry();
	v.hello();
	v.part(1, 11);
	assert.equal(v.decoders.at(-1).state, 'configured');
}
console.log(
	'Late tracks, canvas fallback, lost parts and decoder choice passed'
);
