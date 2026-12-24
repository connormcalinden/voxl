// When the viewer opens, uses and leaves its QUIC connection, with a simulated clock,
// WebTransport and browser permission. tests/quic-wire.mjs covers what is in the datagrams.
import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';

registerHooks({
	resolve(name, context, next) {
		if (!/^\.\.?\/[^.]*$/.test(name)) return next(name, context);
		const { url } = next(name + '.ts', context);
		return { url, format: 'module-typescript', shortCircuit: true };
	},
});

// ---- a world ----
let now = 1000;
let timers = [];
let ids = 0;
let state = 'prompt';
let dials = [];
const add = (every) => (fn, ms) => {
	timers.push({ id: ++ids, fn, at: now + ms, every: every ? ms : 0 });
	return ids;
};
const remove = (id) => (timers = timers.filter((t) => t.id !== id));
const realTimeout = setTimeout;
/** Lets promises and streams get on with it. */
const settle = () => new Promise((done) => realTimeout(done, 2));
async function pass(ms) {
	await settle();
	const end = now + ms;
	for (;;) {
		const next = timers.toSorted((a, b) => a.at - b.at)[0];
		if (!next || next.at > end) break;
		now = Math.max(now, next.at);
		if (next.every) next.at += next.every;
		else remove(next.id);
		next.fn();
		// oxlint-disable-next-line no-await-in-loop
		await settle();
	}
	now = end;
	await settle();
}
class FakeTransport {
	constructor(url, options) {
		this.url = new URL(url);
		this.pins = options.serverCertificateHashes;
		this.ready = new Promise((yes, no) => Object.assign(this, { yes, no }));
		this.closed = new Promise((yes, no) =>
			Object.assign(this, { end: yes, no2: no })
		);
		this.datagrams = {
			incomingHighWaterMark: 1,
			readable: new ReadableStream({ start: (c) => (this.in = c) }),
		};
		this.incomingUnidirectionalStreams = new ReadableStream({
			start: (c) => (this.streams = c),
		});
		dials.push(this);
	}
	async createBidirectionalStream() {
		return {
			writable: new WritableStream({
				write: (b) => void (this.key = new TextDecoder().decode(b)),
			}),
			readable: new ReadableStream({ start: (c) => (this.reply = c) }),
		};
	}
	ok() {
		this.reply.enqueue(new TextEncoder().encode('o'));
		this.reply.enqueue(new TextEncoder().encode('k'));
	}
	close() {
		this.hungUp = true;
		this.no(new Error('closed'));
		this.reply?.error(new Error('closed'));
		this.end();
	}
}
const real = globalThis.performance;
Object.defineProperty(globalThis, 'performance', { value: { now: () => now } });
Object.defineProperty(globalThis, 'navigator', {
	value: {
		platform: 'Linux x86_64',
		permissions: {
			query: async () => {
				if (!state) throw new TypeError('unknown');
				return { state };
			},
		},
	},
});
globalThis.WebTransport = FakeTransport;
globalThis.self = { isSecureContext: true };
Object.assign(globalThis, {
	setTimeout: add(false),
	setInterval: add(true),
	clearTimeout: remove,
	clearInterval: remove,
});
const { quicSession } = await import('../web/src/quic/session');
const { localHost } = await import('../web/src/quic/reach');

function viewer({ page = '192.168.1.5', permission = 'prompt' } = {}) {
	state = permission;
	timers = [];
	dials = [];
	const v = { sent: [], video: [], keyframes: 0 };
	v.s = quicSession({
		host: () => page,
		send: (d) => v.sent.push(d),
		video: (d) => v.video.push(d.at(-1)),
		audio: () => {},
		keyframe: () => v.keyframes++,
		log: () => {},
	});
	return v;
}
const offer = {
	t: 'quic',
	port: 6901,
	hashes: [Buffer.alloc(32, 7).toString('base64')],
	addrs: ['192.168.1.5', '10.0.0.5', 'fd00::5'],
	key: 'k'.repeat(32),
};
/** A keyframe of one stripe in a single datagram, or that message on a stream. */
function datagram(seq, name) {
	const body = 17;
	const d = new Uint8Array(18 + body);
	const w = new DataView(d.buffer);
	d.set([1, 1]);
	w.setUint32(2, seq);
	w.setUint32(6, seq);
	d[11] = 1;
	w.setUint32(14, body);
	d.set([1, 1], 18);
	w.setUint32(20, seq);
	d[18 + 11] = d[18 + 12] = 1;
	d[18 + 16] = name;
	return d;
}
async function connected(options) {
	const v = viewer(options);
	v.s.hello();
	assert.deepEqual(v.sent.splice(0), ['qt,1']);
	v.s.offer(offer);
	await settle();
	v.wt = dials[0];
	v.wt.yes();
	await settle();
	v.wt.ok();
	await settle();
	v.s.epoch(70000);
	v.wt.in.enqueue(datagram(70000, 1));
	await settle();
	assert.deepEqual(v.video, [1]);
	assert.equal(v.s.stats().transport, 'quic');
	return v;
}
const hosts = () => dials.map((d) => d.url.hostname);

// ---- where it may go ----
for (const name of [
	'localhost',
	'mac.local',
	'127.0.0.1',
	'10.1.2.3',
	'172.31.0.1',
	'192.168.0.9',
	'100.100.1.1',
	'[::1]',
	'[fd7a::1]',
	'[fe80::1]',
])
	assert.ok(localHost(name), name);
for (const name of [
	'voxl.example.com',
	'local.example.com',
	'172.32.0.1',
	'100.128.0.1',
	'8.8.8.8',
	'[2a00::1]',
	'fd.example.com',
])
	assert.ok(!localHost(name), name);
for (const [page, permission, expected, blocked] of [
	['192.168.1.5', 'prompt', ['192.168.1.5', '10.0.0.5', '[fd00::5]']],
	['voxl.example.com', 'prompt', ['voxl.example.com'], 'ask'],
	['voxl.example.com', 'denied', ['voxl.example.com'], 'denied'],
	[
		'voxl.example.com',
		'granted',
		['voxl.example.com', '192.168.1.5', '10.0.0.5', '[fd00::5]'],
	],
	// A browser without the question.
	[
		'voxl.example.com',
		'',
		['voxl.example.com', '192.168.1.5', '10.0.0.5', '[fd00::5]'],
	],
]) {
	const v = viewer({ page, permission });
	v.s.hello();
	v.s.offer(offer);
	// oxlint-disable-next-line no-await-in-loop
	await settle();
	assert.deepEqual(hosts(), expected);
	assert.equal(v.s.stats().direct.blocked, blocked);
	assert.equal(dials[0].url.href, `https://${expected[0]}:6901/qt`);
	assert.deepEqual(dials[0].pins[0].value, new Uint8Array(32).fill(7));
	assert.ok(dials[0].datagrams.incomingHighWaterMark > 1);
}

{
	// A click, and only that, may make the browser ask, and it leaves time to answer.
	const v = viewer({ page: 'voxl.example.com' });
	v.s.hello();
	v.s.offer(offer);
	await pass(3100);
	assert.ok(dials.every((d) => d.hungUp));
	assert.deepEqual(v.sent, ['qt,1']);
	dials = [];
	v.s.allow(true, false, true);
	assert.deepEqual(v.sent.splice(0), ['qt,1', 'qt,1']);
	v.s.offer(offer);
	await pass(20_000);
	assert.equal(hosts().length, 4);
	assert.ok(!dials[1].hungUp);
	// Dismissed: not again by itself.
	await pass(6000);
	assert.equal(v.s.stats().direct.trusted, false);
	dials = [];
	await pass(300_000);
	assert.equal(v.sent.pop(), 'qt,1');
	v.s.offer(offer);
	await settle();
	assert.deepEqual(hosts(), ['voxl.example.com']);
	// It worked without a question: no more clicks.
	v.s.allow(true, false, true);
	dials = [];
	v.s.offer(offer);
	await settle();
	dials[2].yes();
	await settle();
	dials[2].ok();
	await settle();
	assert.equal(v.s.stats().direct.trusted, true);
}
{
	// The first to answer shows the key; the next only if that comes to nothing.
	const v = viewer();
	v.s.hello();
	v.s.offer(offer);
	await settle();
	const [a, b, c] = dials;
	b.yes();
	await settle();
	c.yes();
	await settle();
	assert.deepEqual([a.key, b.key, c.key], [undefined, offer.key, undefined]);
	await pass(1100);
	assert.ok(b.hungUp);
	assert.equal(c.key, offer.key);
	c.ok();
	await settle();
	assert.deepEqual([a.hungUp, c.hungUp], [true, undefined]);
	assert.deepEqual(v.sent, ['qt,1']);
}
{
	// A still picture isn't a dead link. A lost last frame is asked for, and silence
	// while the host sends ends it.
	const v = await connected();
	for (let i = 0; i < 20; i++) {
		// oxlint-disable-next-line no-await-in-loop
		await pass(500);
		v.s.ping(2, 70000);
	}
	assert.equal(v.keyframes, 0);
	assert.ok(!v.sent.includes('qt,0'));
	v.sent.length = 0;
	v.s.ping(2, 70001);
	await pass(350);
	assert.equal(v.keyframes, 1);
	assert.ok(!v.wt.hungUp);
	v.wt.in.enqueue(datagram(70001, 2));
	await pass(2000);
	assert.deepEqual(v.video, [1, 2]);
	assert.ok(!v.wt.hungUp);
	v.sent.length = 0;
	v.s.ping(2, 70005);
	await pass(1200);
	assert.ok(v.wt.hungUp);
	assert.deepEqual(v.sent.splice(0), ['qt,0']);
	assert.equal(v.s.stats().transport, 'websocket');
	// What still arrives of it is not shown.
	v.s.epoch(140000);
	assert.deepEqual(v.video, [1, 2]);
	// 30 s, and then every 5 min.
	await pass(29_000);
	assert.deepEqual(v.sent, []);
	await pass(1500);
	assert.deepEqual(v.sent.splice(0), ['qt,1']);
	v.s.offer(offer);
	await pass(3100);
	await pass(290_000);
	assert.deepEqual(v.sent, []);
	await pass(12_000);
	assert.deepEqual(v.sent, ['qt,1']);
}
{
	// The session ends by itself.
	const v = await connected();
	v.sent.length = 0;
	v.wt.end();
	await settle();
	assert.deepEqual(v.sent, ['qt,0']);
}
{
	// A message sent again on a stream closes a gap.
	const v = await connected();
	v.wt.in.enqueue(datagram(70002, 3));
	await pass(100);
	assert.ok(v.sent.includes('qn,70001'));
	assert.deepEqual(v.video, [1]);
	const whole = datagram(70001, 2);
	v.wt.streams.enqueue(
		new ReadableStream({
			start(c) {
				c.enqueue(whole.slice(0, 9));
				c.enqueue(whole.slice(9));
				c.close();
			},
		})
	);
	await settle();
	assert.deepEqual(v.video, [1, 2, 3]);
	// Video on the WebSocket ends that over QUIC, until the next epoch.
	v.s.websocket();
	assert.equal(v.s.stats().transport, 'websocket');
	v.wt.in.enqueue(datagram(70003, 4));
	await pass(3000);
	assert.deepEqual(v.video, [1, 2, 3]);
	assert.ok(!v.wt.hungUp);
	// So does a new size. Datagrams may be ahead of the text that announces them.
	v.s.hello();
	v.wt.in.enqueue(datagram(140000, 5));
	await settle();
	v.s.epoch(140000);
	assert.deepEqual(v.video, [1, 2, 3, 5]);
	await pass(3000);
	assert.ok(!v.wt.hungUp);
	// Switched off in the settings, and the WebSocket gone.
	v.sent.length = 0;
	v.s.allow(false, false, false);
	assert.deepEqual(v.sent.splice(0), ['qt,0']);
	assert.ok(v.wt.hungUp);
	assert.ok(v.s.stats().direct);
	v.s.offer(offer);
	await settle();
	assert.equal(dials.length, 3);
	v.s.allow(true, false, false);
	assert.deepEqual(v.sent.splice(0), ['qt,1']);
	v.s.reset();
	await pass(400_000);
	assert.deepEqual(v.sent, []);
}
{
	delete globalThis.WebTransport;
	const v = viewer();
	v.s.hello();
	assert.deepEqual(v.sent, []);
	assert.equal(v.s.stats().direct, undefined);
}
Object.defineProperty(globalThis, 'performance', { value: real });
console.log(
	'QUIC: addresses, permission, key, silence, retries and resends passed'
);
process.exit();
