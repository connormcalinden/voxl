// The delay readout (web/src/timing.ts) with a clock of the test's own, alone and then in
// the bundled worker with a simulated socket, decoder and <video> track.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { runInNewContext } from 'node:vm';

const build = (file, ...options) =>
	execFileSync(
		process.env.ESBUILD || 'esbuild',
		[`web/src/${file}.ts`, '--bundle', '--target=es2022', ...options],
		{ encoding: 'utf8' }
	);
const { frameTiming } = await import(
	'data:text/javascript,' + encodeURIComponent(build('timing', '--format=esm'))
);

const PACE = 1000 / 60;
const near = (value, expected, by, what) =>
	assert.ok(
		Math.abs(value - expected) <= by,
		`${what}: ${value} instead of ${expected}`
	);
/** Frames in the host's time: `late` is what each waited on the way beyond `trip` / 2. */
function run(frames, { trip = 4, rate = [60, 0], t = frameTiming() } = {}) {
	t.rate(...rate);
	t.rtt(trip);
	let id = 0;
	let last = 0;
	for (const f of frames) {
		id = f.id ?? id + 1;
		const pipe = f.pipe ?? 5;
		// One connection: nothing overtakes.
		last = Math.max(last, 1000 + f.at + pipe + trip / 2 + (f.late ?? 0));
		t.arrived(id, pipe, last);
		if (f.lost) continue;
		t.decoded(id, last + 3);
		t.shown(id, last + 4);
	}
	return { t, now: last + 4, report: t.report(last + 4) };
}
const steady = (n, more = () => ({}), pace = PACE) =>
	Array.from({ length: n }, (_, i) => ({ at: i * pace, ...more(i) }));

{
	const { report } = run(steady(120));
	const expected = { host: 5, network: 2, decode: 3, display: 1, total: 11 };
	for (const [part, ms] of Object.entries(expected))
		for (const p of ['p50', 'p95']) near(report[part][p], ms, 0.01, part + p);
}
{
	// Too little to go by.
	assert.equal(frameTiming().report(), undefined);
	assert.equal(run(steady(19)).report, undefined);
	assert.ok(run(steady(20)).report);
	assert.equal(run(steady(60), { trip: 0 }).report, undefined, 'no round trip');
	const { t, now } = run(steady(60));
	assert.ok(t.report(now + 5000));
	assert.equal(t.report(now + 12_000), undefined, 'paused for long');
	t.reset();
	assert.equal(t.report(now), undefined);
	t.shown(60, now);
	assert.equal(t.report(now), undefined, 'a frame from before the reset');
}
{
	// The network stops for 200 ms every second; what waited then comes at once.
	const stall = (i) => ({ late: i % 60 < 12 ? 200 - (i % 60) * PACE : 0 });
	const { report } = run(steady(300, stall));
	near(report.network.p50, 2, 0.5, 'not held up');
	// One frame in 20 waits longer than about 150 ms.
	near(report.network.p95, 152, 25, 'held up');
	near(report.total.p95, 161, 25, 'in total');
}
{
	// A still picture now and then, or typing, isn't a slow network.
	let at = 0;
	const typing = steady(150, (i) => ({
		at: (at += [40, 170, 90, 33, 600][i % 5]),
	}));
	near(run(typing).report.network.p95, 2, 0.01, 'typing');
	// A change right after a frame waits on the host for its turn.
	const early = steady(100, (i) =>
		i % 2 ? { at: i * PACE - 12, pipe: 17 } : {}
	);
	near(run(early).report.network.p95, 2, 0.01, 'changes close together');
	// Slow to encode is the host's time.
	const slow = run(steady(200, (i) => ({ pipe: i % 10 ? 5 : 20 }))).report;
	near(slow.network.p95, 2, 1, 'slow to encode');
	assert.equal(slow.host.p95, 20);
}
{
	// The host goes faster than asked for another viewer, and never reaches its limit.
	const fast = run(steady(600, undefined, 1000 / 120), { rate: [120, 60] });
	near(fast.report.network.p95, 2, 0.5, 'another viewer');
	const own = run(steady(300, undefined, 1000 / 30), { rate: [120, 30] });
	near(own.report.network.p95, 2, 0.5, '30 fps');
	own.t.rate(120, 30);
	assert.ok(own.t.report(own.now), 'the same rate again changes nothing');
	own.t.rate(120, 60);
	assert.equal(own.t.report(own.now), undefined, 'another pace starts again');
}
{
	// Dropped frames and ids that patches took are left out; ids wrap; a host starts again.
	const gaps = steady(100, (i) => ({ id: 1 + i * 3, lost: i % 4 === 0 }));
	const { t, report, now } = run(gaps);
	assert.equal(report.total.p95.toFixed(3), '11.000');
	const few = run(steady(40, (i) => ({ lost: i % 3 > 0 })));
	assert.equal(few.report, undefined, 'dropped ones are not enough');
	const wrap = run(steady(30, (i) => ({ id: (2 ** 32 - 15 + i) >>> 0 })));
	assert.ok(wrap.report, 'on both sides of the wrap');
	t.arrived(5, 5, now);
	assert.equal(t.report(now), undefined, 'ids going back are another host');
	// Far more frames than it remembers.
	near(
		run(steady(9000, undefined, 2), { rate: [500, 0] }).report.total.p95,
		11,
		0.01,
		'many'
	);
	const debug = run(steady(60, () => ({ pipe: 1.7e8 }))).report;
	assert.equal(debug, undefined, "a debug host's time of day");
}

// ---- in the worker ----
const settle = () => new Promise((done) => setImmediate(done));
function EncodedVideoChunk(init) {
	Object.assign(this, init);
}
{
	const bundle = build('worker', '--minify');
	let socket;
	let tick;
	let page;
	let now = 1000;
	let held = false;
	const posts = [];
	const decoding = [];
	class Socket extends EventTarget {
		static OPEN = 1;
		readyState = 1;
		constructor() {
			super();
			socket = this;
		}
		send() {}
		close() {}
	}
	runInNewContext(bundle, {
		self: {
			location: { search: '' },
			addEventListener: (type, f) => {
				if (type === 'message') page = (data) => f({ data });
			},
			postMessage: (m) => posts.push(m),
		},
		navigator: { platform: 'MacIntel', userAgent: '' },
		WebSocket: Socket,
		VideoDecoder: class {
			state = 'configured';
			constructor(init) {
				Object.assign(this, init);
			}
			configure() {}
			decode({ timestamp }) {
				decoding.push(() => this.output({ timestamp, close() {} }));
			}
			close() {
				this.state = 'closed';
			}
		},
		EncodedVideoChunk,
		performance: { now: () => now },
		setInterval: (f) => (tick = f),
		setTimeout: () => {},
		clearTimeout: () => {},
	});
	const receive = (data) =>
		socket.dispatchEvent(new MessageEvent('message', { data }));
	const delay = () => {
		tick();
		return posts.at(-1).delay;
	};
	const ping = () => receive(JSON.stringify({ t: 'ping', s: 1, rtt: 4 }));
	let hellos = 0;
	function hello() {
		receive(
			JSON.stringify({
				t: 'hello',
				w: 100,
				h: 100,
				maxFrameRate: 60,
				stripes: [
					[0, 50],
					[50, 50],
				],
			})
		);
		hellos++;
	}
	const written = [0, 0];
	/** Resolves the writes in flight. */
	let finish = [];
	const tracks = () =>
		page({
			t: 'tracks',
			hello: hellos,
			tracks: [0, 1].map((i) => ({
				getWriter: () => ({
					write: () => {
						written[i]++;
						return held
							? new Promise((done) => finish.push(done))
							: Promise.resolve();
					},
					close: async () => {},
				}),
				close: async () => {},
			})),
		});
	let id = 0;
	function part(stripe) {
		const b = new Uint8Array(17);
		const v = new DataView(b.buffer);
		[b[0], b[1], b[10], b[12]] = [1, 1, stripe, 2];
		v.setUint32(2, id);
		v.setUint32(6, 70);
		receive(b.buffer);
	}
	/** Two stripes 1 ms apart; the second's decoder is done 4 ms after it came. */
	async function frame() {
		id++;
		part(0);
		now += 1;
		part(1);
		now += 2;
		decoding.shift()();
		now += 2;
		decoding.shift()();
		await settle();
		now += PACE - 5;
	}
	/** An exact patch, which takes an id. */
	function patch() {
		const b = new Uint8Array(15);
		b[0] = 7;
		new DataView(b.buffer).setUint32(2, ++id);
		receive(b.buffer);
	}
	/* oxlint-disable no-await-in-loop */
	async function play(n) {
		for (let i = 0; i < n; i++) {
			await frame();
			if (i % 5 === 0) patch();
		}
	}

	page({
		t: 'init',
		url: 'ws://localhost/ws',
		presentToMain: true,
		canvas: { getContext: () => ({ drawImage() {} }) },
	});
	hello();
	tracks();
	ping();
	await play(10);
	assert.equal(delay(), undefined, 'too few');
	await play(30);
	const first = delay();
	near(first.host.p50, 7, 0.01, 'host');
	near(first.network.p95, 2, 0.01, 'network');
	near(first.decode.p50, 4, 0.01, 'decode, from the last part');
	near(first.display.p95, 0, 0.01, 'display');
	near(first.total.p50, 13, 0.01, 'total');
	assert.ok(written[0] === 40 && written[1] === 40);

	// The tracks take their time: a frame counts as shown once written, or never.
	hello();
	tracks();
	ping();
	held = true;
	for (let i = 0; i < 60; i++) {
		await frame();
		if (i % 2) continue;
		now += 3;
		for (const done of finish.splice(0)) done();
		await settle();
		now -= 3;
	}
	near(delay().display.p95, PACE - 5 + 3, 0.01, 'waiting for the track');
	held = false;
	for (const done of finish.splice(0)) done();
	await settle();

	page({ t: 'video', on: false });
	now += 11_000;
	assert.equal(delay(), undefined, 'paused');
	page({ t: 'video', on: true });
	ping();
	await play(30);
	near(delay().total.p95, 13, 0.01, 'resumed');
	page({ t: 'send', d: 'fr,30' });
	assert.equal(delay(), undefined, 'another frame rate');
	await play(30);
	ping();
	assert.ok(delay());
	socket.dispatchEvent(new Event('close'));
	assert.equal(delay(), undefined, 'disconnected');
}
console.log(
	'Frame delay: parts, held-up frames, pauses, resets and drops passed'
);
