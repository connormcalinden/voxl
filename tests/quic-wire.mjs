// The viewer's half of the QUIC datagrams: the vectors shared with src/quic/wire.rs, damaged
// input, the rules for order and time, and thousands of frames over a bad simulated link.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';

// The bundler finds './fec' without its extension, Node doesn't.
registerHooks({
	resolve(name, context, next) {
		if (!/^\.\.?\/.*\/?[^./]+(\.ts)?$/.test(name)) return next(name, context);
		const url = next(name.replace(/(\.ts)?$/, '.ts'), context).url;
		return { url, format: 'module-typescript', shortCircuit: true };
	},
});
const { inv, mul } = await import('../web/src/quic/fec.ts');
const { HEAD, Joiner, MAX_DATAGRAM } = await import('../web/src/quic/wire.ts');
const { Orderer } = await import('../web/src/quic/order.ts');

const fixture = new URL('fixtures/quic-wire.json', import.meta.url);
const vectors = JSON.parse(readFileSync(fixture, 'utf8'));
const bytes = (base64) => new Uint8Array(Buffer.from(base64, 'base64'));
const same = (a, b) => Buffer.compare(a, b) === 0;

function random(seed) {
	let a = seed >>> 0;
	return () => {
		a = (a + 0x6d2b79f5) >>> 0;
		let t = Math.imul(a ^ (a >>> 15), 1 | a);
		t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
		return ((t ^ (t >>> 14)) >>> 0) / 2 ** 32;
	};
}

/** As `split` in src/quic/wire.rs; the group number is taken from `groups.next`. */
function split(kind, key, seq, groups, message, parity, max = 1200) {
	const shards = Math.ceil(message.length / (max - HEAD));
	const size = Math.ceil(message.length / shards);
	const out = [];
	for (let place = 0; place * 32 < shards; place++) {
		const k = Math.min(32, shards - place * 32);
		const m = Math.min(
			32,
			Math.max(Math.ceil(k * Math.fround(parity) - 1e-3), parity > 0 ? 1 : 0)
		);
		const first = out.length;
		for (let i = 0; i < k + m; i++) {
			const d = new Uint8Array(HEAD + size);
			const v = new DataView(d.buffer);
			d[0] = kind;
			d[1] = (key ? 1 : 0) | (i < k ? 0 : 2);
			v.setUint32(2, seq);
			v.setUint32(6, groups.next);
			d.set([i, k, m, place], 10);
			v.setUint32(14, message.length);
			if (i < k) {
				const at = (place * 32 + i) * size;
				d.set(message.subarray(at, at + size), HEAD);
			} else
				for (let j = 0; j < k; j++) {
					const from = out[first + j];
					const c = inv(i ^ j);
					for (let n = HEAD; n < d.length; n++) d[n] ^= mul(c, from[n]);
				}
			out.push(d);
		}
		groups.next = (groups.next + 1) >>> 0;
	}
	return out;
}

function sharedVectors() {
	assert.equal(vectors.header, HEAD);
	assert.equal(vectors.max_datagram, MAX_DATAGRAM);
	for (const [a, b, product] of vectors.products)
		assert.equal(mul(a, b), product);
	for (const { data_count: k, parity_count: m, rows } of vectors.weights)
		assert.deepEqual(
			rows,
			Array.from({ length: m }, (_, i) =>
				Array.from({ length: k }, (__, j) => inv((k + i) ^ j))
			)
		);
	const messages = new Map();
	for (const v of vectors.messages) {
		const message = bytes(v.message);
		const datagrams = v.datagrams.map(bytes);
		const groups = { next: v.group };
		// What the rest of this test sends is what the host would.
		const mine = split(v.kind, v.key, v.seq, groups, message, v.parity, v.max);
		assert.deepEqual(mine, datagrams, v.name);
		assert.equal(groups.next, v.next_group);
		messages.set(v.name, { ...v, message, datagrams });
	}
	let steps = 0;
	for (const join of vectors.joins) {
		const joiner = new Joiner(vectors.window);
		for (const step of join.steps) {
			const d = step.of
				? messages.get(step.of).datagrams[step.i]
				: bytes(step.raw);
			const got = joiner.push(d.slice());
			const where = `${join.name}: ${step.why ?? step.of + ' ' + step.i}`;
			if (!step.out) assert.equal(got, null, where);
			else {
				const { kind, seq, key, message } = messages.get(step.out);
				assert.deepEqual([got?.kind, got?.seq, got?.key], [kind, seq, key]);
				assert.ok(same(got.data, message), where);
			}
			steps++;
		}
	}
	return `${messages.size} messages, ${vectors.joins.length} joins, ${steps} datagrams`;
}

/** Any `k` of a group's shards are enough, whichever they are. */
function everyLoss() {
	const rng = random(1);
	const message = Uint8Array.from({ length: 6 * 37 - 5 }, () => rng() * 256);
	const all = split(1, true, 5, { next: 9 }, message, 0.5, HEAD + 37);
	assert.equal(all.length, 9);
	for (let mask = 0; mask < 1 << 9; mask++) {
		const joiner = new Joiner();
		const out = all
			.filter((_, i) => (mask >> i) & 1)
			.map((d) => joiner.push(d))
			.filter(Boolean);
		const enough = mask.toString(2).replaceAll('0', '').length >= 6;
		assert.equal(out.length, enough ? 1 : 0);
		if (enough) assert.ok(same(out[0].data, message));
	}
	// The largest group, with only parity left.
	const big = Uint8Array.from({ length: 32 * 100 }, () => rng() * 256);
	const joiner = new Joiner();
	const only = split(1, false, 5, { next: 9 }, big, 1, HEAD + 100).slice(32);
	const out = only.map((d) => joiner.push(d)).filter(Boolean);
	assert.ok(out.length === 1 && same(out[0].data, big));
	assert.equal(joiner.video.memory, 0);
}

/** An orderer and what it gave, in order. */
function rig({ rtt = 20, jitter = 2, epoch = 0 } = {}) {
	const log = [];
	const o = new Orderer({
		video: (d) => log.push(`v${d[15]}`),
		audio: (d) => log.push(`a${d[1]}`),
		send: (s) => s.startsWith('qf') || log.push(s),
		keyframe: () => log.push('kf'),
	});
	o.setRtt(rtt, jitter);
	if (epoch !== null) o.epoch(epoch, 0);
	return { o, log, take: () => log.splice(0).join(' ') };
}

/** A video message that says its number in its last header byte. */
function video(seq, { key = false, stripe = 0, stripes = 1, size = 40 } = {}) {
	const d = new Uint8Array(size);
	d.set([1, key ? 1 : 0]);
	d.set([stripe, stripes, stripes, 0, 0, seq & 255], 10);
	return d;
}
const groups = { next: 0 };
/** Its datagrams: one, or as many as `n`. */
function sent(seq, { n = 1, parity = 0, ...rest } = {}) {
	const message = video(seq, { ...rest, size: 40 * n });
	return split(1, !!rest.key, seq, groups, message, parity, HEAD + 40);
}
/** The same on a stream. */
const again = (seq, o = {}) =>
	split(1, !!o.key, seq, groups, video(seq, o), 0, 1200)[0];

/** Moves time on, ticking when asked to, as a timer would. */
function until(o, from, to) {
	while (o.due <= to) {
		const t = Math.max(from, o.due);
		o.tick(t);
		from = t;
	}
	return to;
}

/** One of two stripes. */
const half = (stripe, key) => ({ stripe, stripes: 2, key });

function rules() {
	const key = { key: true };
	{
		// Asked for once, 12 ms after a later one came; the answer lets the rest go.
		const { o, take } = rig();
		o.datagram(sent(0, key)[0], 0);
		o.datagram(sent(2)[0], 10);
		o.datagram(sent(3)[0], 15);
		assert.equal(take(), 'v0');
		until(o, 15, 21.9);
		assert.equal(take(), '');
		until(o, 21.9, 50);
		assert.equal(take(), 'qn,1');
		o.resent(again(1), 55);
		o.resent(again(1), 56);
		o.datagram(sent(1)[0], 57);
		assert.equal(take(), 'v1 v2 v3');
		until(o, 57, 5000);
		assert.equal(take(), '');
	}
	{
		// A longer round trip gives it more time: rtt/2 + jitter, then 2 rtt.
		const { o, take } = rig({ rtt: 100, jitter: 10 });
		o.datagram(sent(0, key)[0], 0);
		o.datagram(sent(2)[0], 0);
		until(o, 0, 59);
		assert.equal(take(), 'v0');
		until(o, 59, 259);
		assert.equal(take(), 'qn,1');
		until(o, 259, 261);
		assert.equal(take(), 'kf');
		// Nothing goes on without a keyframe, and it is asked for again, ever less often.
		o.datagram(sent(3)[0], 262);
		o.resent(again(1), 263);
		until(o, 263, 2000);
		assert.equal(take(), 'kf kf');
		o.datagram(sent(5)[0], 2001);
		o.datagram(sent(4, key)[0], 2002);
		until(o, 2002, 9000);
		assert.equal(take(), 'v4 v5');
	}
	{
		// A keyframe that is already here is used when the time is up, without asking.
		const { o, take } = rig();
		o.datagram(sent(0, key)[0], 0);
		o.datagram(sent(2)[0], 0);
		o.datagram(sent(3, key)[0], 1);
		o.datagram(sent(4)[0], 2);
		until(o, 2, 1000);
		assert.equal(take(), 'v0 qn,1 v3 v4');
	}
	{
		// The last message lacks a datagram and nothing follows: it is asked for all the same.
		const { o, take } = rig();
		o.datagram(sent(0, key)[0], 0);
		o.datagram(sent(1, { n: 3 })[0], 0);
		until(o, 0, 30);
		assert.equal(take(), 'v0 qn,1');
	}
	{
		// Sent again as datagrams, slowly: not given up while they come, but not for ever.
		const { o, take } = rig();
		o.datagram(sent(0, key)[0], 0);
		o.datagram(sent(2)[0], 0);
		const all = sent(1, { n: 30 });
		for (let i = 0; i < 20; i++) o.datagram(all[i], until(o, i * 5, i * 5 + 5));
		assert.equal(take(), 'v0 qn,1');
		for (let i = 20; i < 29; i++)
			o.datagram(all[i], until(o, i * 5, i * 5 + 5));
		assert.equal(take(), 'kf');
	}
	{
		// Stripes: after a break each needs its own keyframe, and the screen's keyframe is
		// waited for from its first stripe on.
		const { o, take } = rig();
		o.datagram(sent(0, half(0, true))[0], 0);
		o.datagram(sent(1, half(1, true))[0], 0);
		o.datagram(sent(3, half(1, false))[0], 1);
		until(o, 1, 100);
		assert.equal(take(), 'v0 v1 qn,2 kf');
		o.datagram(sent(5, half(1, true))[0], 101);
		assert.equal(take(), '');
		o.datagram(sent(4, half(0, true))[0], 102);
		assert.equal(take(), 'v4 v5');
		// Only one of the two: the other stripe stays as it is.
		o.datagram(sent(7, half(1, false))[0], 110);
		until(o, 110, 300);
		assert.equal(take(), 'qn,6 kf');
		o.datagram(sent(8, half(0, true))[0], 301);
		o.datagram(sent(9, half(0, false))[0], 302);
		o.datagram(sent(10, half(1, false))[0], 303);
		assert.equal(take(), 'v8 v9');
		until(o, 303, 700);
		assert.equal(take(), 'kf');
		o.datagram(sent(11, half(1, true))[0], 701);
		o.datagram(sent(12, half(0, false))[0], 702);
		assert.equal(take(), 'v11 v12');
	}
	{
		// Epochs: what comes before the text waits for it, and the old one's rest is dropped.
		const next = 70000;
		const { o, take } = rig({ epoch: null });
		o.datagram(sent(3, key)[0], 0);
		o.datagram(sent(4)[0], 0);
		until(o, 0, 100);
		assert.equal(take(), '');
		o.epoch(3, 100);
		assert.equal(take(), 'v3 v4');
		o.datagram(sent(next, key)[0], 101);
		o.datagram(sent(next + 2)[0], 101);
		o.datagram(sent(6)[0], 102);
		until(o, 102, 110);
		assert.equal(take(), '');
		o.epoch(next, 111);
		assert.equal(take(), 'v112');
		o.datagram(sent(5)[0], 112);
		o.datagram(sent(next + 1)[0], 112);
		assert.equal(take(), 'v113 v114');
		// Back on the WebSocket: nothing more, and nothing is asked for.
		o.datagram(sent(next + 4)[0], 113);
		o.stopVideo();
		o.datagram(sent(next + 3)[0], 114);
		o.datagram(sent(next + 5, key)[0], 114);
		until(o, 114, 5000);
		assert.equal(take(), '');
		assert.equal(o.due, Infinity);
	}
	{
		// The numbers wrap.
		const last = 2 ** 32 - 1;
		const { o, take } = rig({ epoch: last - 1 });
		for (const s of [last - 1, 1, last, 0])
			o.datagram(sent(s, { key: s === last - 1 })[0], 0);
		assert.equal(take(), 'v254 v255 v0 v1');
	}
	{
		// A busy thread reads what has come before it calls anything missing.
		const { o, take } = rig();
		o.datagram(sent(0, key)[0], 0);
		o.datagram(sent(2)[0], 0);
		o.tick(400);
		assert.equal(take(), 'v0');
		o.datagram(sent(1)[0], 400);
		assert.equal(take(), 'v1 v2');
	}
	{
		// Timers in a hidden page come late every time: still something is done.
		const { o, take } = rig();
		o.datagram(sent(0, key)[0], 0);
		o.datagram(sent(2)[0], 0);
		for (let t = 1000; t < 9000; t += 1000) o.tick(t);
		assert.match(take(), /^v0 qn,1 kf/);
	}
	{
		// Audio: overtaken ones are put right, lost ones left out and never asked for.
		const { o, take } = rig({ epoch: null });
		const audio = (seq) =>
			split(2, false, seq, groups, Uint8Array.of(2, seq), 0)[0];
		o.datagram(audio(5), 0);
		o.datagram(audio(7), 10);
		o.datagram(audio(6), 12);
		o.datagram(audio(9), 30);
		assert.equal(take(), 'a5 a6 a7');
		until(o, 30, 36);
		assert.equal(take(), 'a9');
		o.datagram(audio(8), 37);
		o.datagram(audio(9), 37);
		o.datagram(audio(200), 40);
		until(o, 40, 5000);
		assert.equal(take(), 'a200');
	}
	{
		// The counts: each datagram once, and lost ones when they are overdue.
		const { log, o } = rig();
		const told = [];
		o.out.send = (s) => (s.startsWith('qf') ? told.push(s) : log.push(s));
		o.datagram(sent(0, key)[0], 0);
		const [a, , c, p] = sent(1, { n: 3, parity: 0.3 });
		for (const d of [a, a, c, p, p]) o.datagram(d, 1);
		o.datagram(sent(2)[0], 2);
		o.datagram(sent(4)[0], 3);
		assert.deepEqual(log, ['v0', 'v1', 'v2']);
		until(o, 3, 5000);
		assert.deepEqual(told, ['qf,4,6,2,1']);
		assert.equal(o.totals.received, 6);
	}
}

/** Whatever comes, nothing throws and memory stays bounded. */
function damaged() {
	const rng = random(3);
	const { o, take } = rig();
	const joiner = new Joiner();
	let now = 0;
	const feed = (d) => {
		joiner.push(d);
		now += rng() / 4;
		o.datagram(d, now);
		if (rng() < 0.01) o.resent(d, now);
		for (const lane of [joiner.video, joiner.audio, o.v, o.a])
			assert.ok(lane.memory >= 0 && lane.memory <= 33 << 20);
		assert.ok(o.early.length <= 8192 && o.held <= 65 << 20 && o.held >= 0);
	};
	for (let i = 0; i < 40000; i++) {
		const seq = (rng() < 0.9 ? now * 4 : rng() * 2 ** 32) >>> 0;
		const all = sent(seq, {
			n: 1 + ((rng() * 5) | 0),
			key: rng() < 0.1,
			stripes: 1 + ((rng() * 3) | 0),
			stripe: (rng() * 4) | 0,
			parity: 0.4,
		});
		const d = all[(rng() * all.length) | 0];
		for (let n = (rng() * 3) | 0; n > 0; n--)
			d[(rng() * HEAD) | 0] = rng() * 256;
		feed(rng() < 0.05 ? d.subarray(0, rng() * d.length) : d);
	}
	// Claims to be the first shards of messages of 9 MB.
	for (let seq = 0; seq < 3000; seq++) {
		const d = new Uint8Array(1200).fill(1);
		new DataView(d.buffer).setUint32(2, seq);
		d.set([0, 0, 0, 0, 0, 32, 0, 0], 6);
		new DataView(d.buffer).setUint32(14, 9 << 20);
		d[1] = 0;
		feed(d);
	}
	// And it still works afterwards.
	take();
	o.clear();
	assert.ok(o.held === 0 && o.due === Infinity);
	o.epoch(3e9, ++now);
	o.datagram(sent(3e9, { key: true })[0], now);
	assert.match(take(), /v0$/);
}

/** Things to do in order of time. */
class Agenda {
	list = [];
	n = 0;
	at(t, run) {
		const { list } = this;
		const e = { t, n: this.n++, run };
		let i = list.push(e) - 1;
		while (i) {
			const p = (i - 1) >> 1;
			if (list[p].t <= t) break;
			list[i] = list[p];
			i = p;
		}
		list[i] = e;
	}
	next() {
		const { list } = this;
		const first = list[0];
		const e = list.pop();
		if (!list.length) return first;
		let i = 0;
		for (;;) {
			let c = 2 * i + 1;
			if (c >= list.length) break;
			const o = list[c + 1];
			if (o && (o.t < list[c].t || (o.t === list[c].t && o.n < list[c].n))) c++;
			if (e.t < list[c].t || (e.t === list[c].t && e.n < list[c].n)) break;
			list[i] = list[c];
			i = c;
		}
		list[i] = e;
		return first;
	}
}

/**
 * A host sending `frames` at 60 a second over a link that loses, delays, reorders and
 * repeats, both ways, and a decoder that checks all it is given.
 */
function simulate({ seed, frames, loss, burst = 1, rtt, jitter, stripes = 1 }) {
	const rng = random(seed);
	const agenda = new Agenda();
	const number = { next: 0 };
	let now = 0;
	let seq = 0xffffff00;
	let audioSeq = 0;
	/** Its messages, by number, and those lately sent again. */
	const host = new Map();
	const resent = new Set();
	let wantKey = true;
	let hostSends = true;
	let bad = false;
	let clean = false;

	const got = {
		video: 0,
		audio: 0,
		frames: 0,
		keyframes: 0,
		asked: 0,
		freeze: 0,
	};
	let last = null;
	let lastAudio = -1;
	let shownAt = 0;
	/** The newest message each stripe's decoder has. */
	let decoded = new Map();
	const o = new Orderer({
		video(d) {
			const at = new DataView(d.buffer, d.byteOffset).getUint32(16);
			const m = host.get(at);
			assert.ok(m && same(d, m.message), 'not what was sent');
			assert.ok(
				last === null || ((at - last) | 0) > 0,
				'twice or out of order'
			);
			assert.equal(m.epoch, viewerEpoch, 'from another epoch');
			// A decoder can only use what builds on the message before.
			if (!m.key) assert.equal(decoded.get(m.stripe), m.builds, 'a gap');
			decoded.set(m.stripe, at);
			last = at;
			got.video++;
			if (m.stripe === 0) {
				got.frames++;
				got.freeze = Math.max(got.freeze, now - shownAt);
				shownAt = now;
			}
			got.newest = at;
		},
		audio(d) {
			const at = new DataView(d.buffer, d.byteOffset).getUint32(1);
			assert.ok(at > lastAudio, 'audio twice or out of order');
			lastAudio = at;
			got.audio++;
		},
		send(s) {
			const [what, ...n] = s.split(',');
			if (what === 'qf')
				return n.forEach((x) => assert.ok(+x >= 0 && Number.isInteger(+x)));
			got.asked++;
			const which = +n[0];
			// The WebSocket: late, but never lost.
			agenda.at(now + rtt / 2, () => {
				const m = host.get(which);
				assert.ok(!resent.has(which), 'asked for twice');
				resent.add(which);
				if (!m || m.epoch !== epoch || now - m.at > 250) return;
				const one = new Uint8Array(HEAD + m.message.length);
				one.set([1, m.key ? 1 : 0]);
				const v = new DataView(one.buffer);
				v.setUint32(2, which);
				one.set([0, 1, 0, 0], 10);
				v.setUint32(14, m.message.length);
				one.set(m.message, HEAD);
				const tries = !clean && rng() < loss ? rtt * 1.5 : 0;
				agenda.at(now + rtt / 2 + tries, () => o.resent(one, now));
			});
		},
		keyframe: () => agenda.at(now + rtt / 2, () => (wantKey = true)),
	});
	o.setRtt(rtt, jitter);

	let epoch = 0;
	let viewerEpoch = 0;
	let builds = [];
	function newEpoch() {
		const e = ++epoch;
		if (e > 1) seq = (seq + (1 << 16)) >>> 0;
		const first = seq;
		builds = [];
		wantKey = true;
		hostSends = true;
		agenda.at(now + rtt / 2, () => {
			viewerEpoch = e;
			// Until now the WebSocket had the picture.
			shownAt = now;
			decoded = new Map();
			o.epoch(first, now);
		});
	}
	function send(datagrams, over) {
		datagrams.forEach((d, i) => {
			const t = now + (over * i) / datagrams.length;
			// Losses come in runs of `burst` on average, and the share is `loss`.
			if (bad) bad = rng() < 1 - 1 / burst;
			else bad = rng() < loss / (1 - loss) / burst;
			if (bad && !clean) return;
			const trip = () => rtt / 2 + (clean ? 0 : rng() ** 3 * jitter * 2);
			const arrive = () => o.datagram(d.slice(), now);
			agenda.at(t + trip(), arrive);
			if (!clean && rng() < 0.01) agenda.at(t + trip(), arrive);
		});
	}
	function frame(n) {
		clean = n > frames - 60;
		if (n % 1500 === 0 || n % 1500 === 1200) newEpoch();
		// To the WebSocket and back.
		if (n % 1500 === 1000) {
			hostSends = false;
			agenda.at(now + rtt / 2, () => o.stopVideo());
		}
		if (hostSends) {
			const key = wantKey;
			wantKey = false;
			if (key) got.keyframes++;
			for (let stripe = 0; stripe < stripes; stripe++) {
				const size = key ? 20000 + rng() * 60000 : 30 + rng() ** 4 * 30000;
				const message = new Uint8Array(size | 0);
				const v = new DataView(message.buffer);
				for (let i = 20; i + 4 <= message.length; i += 97)
					v.setUint32(i, (rng() * 2 ** 32) >>> 0);
				message.set([1, key ? 1 : 0]);
				message.set([stripe, stripes, stripes], 10);
				v.setUint32(16, seq);
				host.set(seq, {
					message,
					key,
					stripe,
					epoch,
					at: now,
					builds: builds[stripe],
				});
				host.delete((seq - 4000) >>> 0);
				builds[stripe] = seq;
				const parity = loss ? Math.min(0.4, loss * 2) : 0;
				send(split(1, key, seq, number, message, parity), 8);
				got.last = seq;
				seq = (seq + 1) >>> 0;
			}
		}
		const sound = new Uint8Array(160);
		sound[0] = 2;
		new DataView(sound.buffer).setUint32(1, audioSeq);
		send(split(2, false, audioSeq++, number, sound, loss ? 0.01 : 0), 0);
		if (n + 1 < frames) agenda.at(now + 1000 / 60, () => frame(n + 1));
	}
	agenda.at(0, () => frame(0));
	const end = (frames * 1000) / 60 + 3000;
	for (;;) {
		// A timer is a little late.
		const due = Math.max(now, o.due) + 0.3;
		const next = agenda.list[0];
		if (Math.min(due, next?.t ?? Infinity) > end) break;
		if (next && next.t <= due) {
			now = Math.max(now, next.t);
			agenda.next().run();
		} else {
			now = due;
			o.tick(now);
		}
	}
	assert.equal(got.newest, got.last, 'video never came back');
	assert.equal(lastAudio, audioSeq - 1);
	assert.ok(o.v.memory === 0 && o.held === 0, 'something was left behind');
	return { ...got, sentAudio: audioSeq, totals: o.totals };
}

function links() {
	const lines = [];
	let most = 0;
	const cases = [
		{ loss: 0, rtt: 1, jitter: 0 },
		{ loss: 0, rtt: 40, jitter: 20 },
		{ loss: 0.01, rtt: 40, jitter: 3 },
		{ loss: 0.03, rtt: 40, jitter: 10, stripes: 4 },
		{ loss: 0.05, rtt: 10, jitter: 5, burst: 4 },
		{ loss: 0.1, rtt: 80, jitter: 20, burst: 6, stripes: 2 },
		{ loss: 0.25, rtt: 40, jitter: 10, burst: 3 },
	];
	cases.forEach((c, i) => {
		const r = simulate({ seed: 100 + i, frames: 3000, ...c });
		most += r.frames;
		// Two breaks of 200 frames are meant, back on the WebSocket.
		const of = 3000 - 400;
		const line = `loss ${c.loss * 100}% rtt ${c.rtt}: ${r.frames}/${of} frames, ${r.asked} asked for, ${r.totals.gaveUp} given up, ${r.keyframes} keyframes, longest wait ${r.freeze.toFixed(0)} ms, ${r.audio}/${r.sentAudio} audio`;
		lines.push(line);
		// The last ones may be overtaken by the switch to the WebSocket.
		if (!c.loss) assert.ok(r.frames >= of - 4, line);
		if (!c.loss) assert.equal(r.totals.lost, 0, line);
		if (c.loss <= 0.05) assert.ok(r.frames > of * 0.9, line);
		// Whatever is lost, the picture is soon back.
		assert.ok(r.freeze < (c.loss <= 0.05 ? 400 : 2500), line);
		// Counted by the viewer as the link lost them.
		const lost = r.totals.lost / (r.totals.lost + r.totals.received);
		assert.ok(
			Math.abs(lost - c.loss) <= 0.01 + c.loss * 0.4,
			`${line} ${lost}`
		);
	});
	// Many short ones, to meet rarer turns of events.
	for (let seed = 0; seed < 60; seed++) {
		const pick = random(seed + 5000);
		const r = simulate({
			seed,
			frames: 300,
			loss: pick() ** 2 * 0.4,
			burst: 1 + pick() * 8,
			rtt: 1 + pick() * 150,
			jitter: pick() * 30,
			stripes: 1 + ((pick() * 4) | 0),
		});
		most += r.frames;
	}
	return [...lines, `${most} frames in all`];
}

/** MB of video a second through the orderer, by how many shards each group lacks. */
function speed() {
	const rng = random(9);
	const lines = [];
	for (const lacks of [0, 1, 3, 8]) {
		const batch = [];
		const message = Uint8Array.from({ length: 32 * 1182 }, () => rng() * 256);
		message.set([1, 1]);
		message.set([0, 1, 1], 10);
		let size = 0;
		for (let seq = 0; seq < 200; seq++)
			for (const d of split(1, true, seq, groups, message, 0.25).slice(
				lacks,
				32 + lacks
			))
				batch.push(d);
		let most = 0;
		for (let round = 0; round < 12; round++) {
			let count = 0;
			const o = new Orderer({
				video: () => count++,
				audio() {},
				send() {},
				keyframe() {},
			});
			o.epoch(0, 0);
			const start = performance.now();
			for (const d of batch) o.datagram(d, 0);
			const s = (performance.now() - start) / 1000;
			assert.equal(count, 200);
			size = (200 * message.length) / 1e6;
			most = Math.max(most, size / s);
		}
		const perSecond = ((most * 1e6) / 1182 / 1e6).toFixed(2);
		lines.push(
			`${lacks} of 32 shards lost: ${most.toFixed(0)} MB/s, ${perSecond} million datagrams/s`
		);
	}
	return lines;
}

console.log('shared vectors:', sharedVectors());
everyLoss();
rules();
damaged();
for (const line of [...links(), ...speed()]) console.log(line);
console.log('quic-wire: ok');
