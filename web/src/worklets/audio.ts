// Adaptive jitter buffer. Receives planar Float32 [L, R] chunks on a MessagePort and
// plays them as late as the network has recently needed, and no later.
import type { PcmChunk } from '../protocol';

const MS = 48;
/** Audio that should be left over at the worst moment of the last SLOTS seconds. */
const SPARE = 5 * MS;
/** Queued before playing starts: a packet, the browser's own output block, and SPARE. */
const START = 25 * MS;
/** Most that gaps add to START. A longer gap adds nothing: waiting couldn't cover it. */
const MAX_EXTRA = 80 * MS;
/** Never more than this waits, whatever happened. */
const MAX = 200 * MS;
/** Playback speed correction, 0.5% (9 cents): sheds or gains 5 ms every second. */
const BEND = 0.005;
const SLOTS = 30;
/** Seconds an isolated gap keeps playback later; one that comes back stays for SLOTS. */
const ONCE = 4;
const SETTLED = 3;
/** The host sends a second of silence before it stops sending: a longer pause isn't a gap. */
const IDLE = 0.9;
/** After this much silence (samples), up to FAINT, the host may have stopped sending. */
const SILENCE = 800 * MS;
const FAINT = 1e-4;
/** Output that stood still this long (ms) was a device change or a page not yet allowed to
 * play. Longer than any device's own blocks. */
const STALLED = 120;

class PcmPlayer extends AudioWorkletProcessor {
	private cap = 48000; // 1 s ring
	private l = new Float32Array(this.cap);
	private r = new Float32Array(this.cap);
	private rd = 0;
	private wr = 0;
	private fill = 0;
	/** Playing position between samples, 0 unless the speed was just corrected. */
	private frac = 0;
	private rate = 1;
	/** The next block ends on a whole sample, and exact copying resumes. */
	private settle = false;
	private playing = false;
	private extra = 0;
	/** When the last chunk came, and when the oldest one waiting to start did. */
	private last = -1;
	private waiting = -1;
	/** Ran out of audio and nothing came since. */
	private dry = false;
	private dryAt = 0;
	/** Samples of silence that came last. */
	private silent = 0;
	private gapAt = -Infinity;
	/** Least audio left in each of the last seconds, as if at today's queue length. */
	private lows: number[] = Array.from({ length: SLOTS }, () => Infinity);
	private slot = 0;
	private slotEnd = 0;
	/** Playing stopped for lack of audio, not because the host was silent. */
	private gap = false;
	/** Seconds to remember it. */
	private learned = 0;
	/** When this last ran, by the wall clock: the audio clock stops with the output. */
	private ran = 0;

	constructor() {
		super();
		this.port.addEventListener(
			'message',
			(e: MessageEvent<{ port?: MessagePort }>) => {
				const port = e.data.port;
				if (!port) return;
				port.addEventListener('message', (m: MessageEvent<PcmChunk>) =>
					this.push(m.data)
				);
				// Unlike assigning onmessage, addEventListener doesn't start a port.
				port.start();
			}
		);
		this.port.start();
	}

	private drop(n: number) {
		this.rd = (this.rd + n) % this.cap;
		this.fill -= n;
		for (let i = 0; i < SLOTS; i++) this.lows[i] -= n;
	}

	private push({ l, r }: PcmChunk) {
		const paused = this.silent >= SILENCE;
		for (let i = 0; i < l.length; i++) {
			const [x, y] = [l[i], r ? r[i] : l[i]];
			this.l[this.wr] = x;
			this.r[this.wr] = y;
			this.wr = (this.wr + 1) % this.cap;
			if (Math.abs(x) > FAINT || Math.abs(y) > FAINT) this.silent = 0;
			else this.silent++;
		}
		this.fill += l.length;
		if (this.dry && !paused && currentTime - this.last < IDLE) {
			this.gap = true;
			// Playing this much later would have covered it.
			const late = (currentTime - this.dryAt) * sampleRate;
			if (late <= MAX_EXTRA) {
				const again = currentTime - this.gapAt < SLOTS;
				this.extra = Math.min(this.extra + late, MAX_EXTRA);
				this.learned = again ? SLOTS : ONCE;
				// The page is still busy loading at first: that won't come back.
				if (currentTime > SETTLED) this.gapAt = currentTime;
			}
		} else if (this.dry) this.gap = false;
		this.dry = false;
		this.last = currentTime;
		if (!this.playing && this.waiting < 0) this.waiting = currentTime;
		if (this.fill > MAX) {
			this.drop(Math.floor(this.fill - START - this.extra));
			// They were measured on what is gone; as they are, playback would slow down.
			this.lows.fill(Infinity);
		}
	}

	private start(): boolean {
		if (!this.fill) return false;
		const start = START + this.extra;
		// A sound shorter than the buffer still plays, once it has waited as long.
		if (this.fill < start && (currentTime - this.waiting) * sampleRate < start)
			return false;
		// After a gap, skip what should have played during it instead of staying late.
		if (this.gap && this.fill > start) this.drop(Math.floor(this.fill - start));
		this.playing = true;
		this.frac = 0;
		this.rate = 1;
		this.settle = false;
		this.lows.fill(Infinity);
		if (this.learned) this.lows[(this.slot + this.learned) % SLOTS] = SPARE;
		this.learned = 0;
		this.slotEnd = currentTime + 1;
		return true;
	}

	/** Speeds up or slows down by a hair to keep the spare audio at what is needed. */
	private steer() {
		const s = this.slot;
		if (this.fill < this.lows[s]) this.lows[s] = this.fill;
		let low = Infinity;
		for (let i = 0; i < SLOTS; i++) if (this.lows[i] < low) low = this.lows[i];
		const want = SPARE;
		if (currentTime >= this.slotEnd) {
			this.slotEnd = currentTime + 1;
			this.slot = (s + 1) % SLOTS;
			this.lows[this.slot] = Infinity;
			// Judge by whole seconds only; act until it is right.
			if (low > want + 2 * MS) this.rate = 1 + BEND;
			else if (low < want / 2) this.rate = 1 - BEND;
		}
		if (this.rate !== 1 && (this.rate > 1 ? low <= want : low >= want))
			this.settle = true;
	}

	process(_: Float32Array[][], outputs: Float32Array[][]) {
		const [a, b] = outputs[0];
		const n = a.length;
		const now = Date.now();
		if (now - this.ran > STALLED) {
			// What came meanwhile is old: start again without it.
			this.playing = false;
			this.gap = true;
			this.waiting = this.fill ? currentTime : -1;
		}
		this.ran = now;
		if (!this.playing && !this.start()) return true;
		// The interpolation reads one sample before and two after.
		if (this.fill < Math.ceil(n * this.rate) + 3) {
			const left = Math.min(this.fill, n);
			for (let i = 0; i < left; i++) {
				const g = 1 - i / left;
				a[i] = this.l[this.rd] * g;
				if (b) b[i] = this.r[this.rd] * g;
				this.rd = (this.rd + 1) % this.cap;
			}
			// A stray sample or two left would pass for the start of a new sound.
			this.rd = this.wr;
			this.fill = 0;
			this.playing = false;
			this.waiting = -1;
			this.dry = true;
			this.dryAt = currentTime;
			return true;
		}
		if (this.rate === 1) {
			for (let i = 0; i < n; i++) {
				a[i] = this.l[this.rd];
				if (b) b[i] = this.r[this.rd];
				this.rd = (this.rd + 1) % this.cap;
			}
			this.fill -= n;
		} else {
			const from = this.rd;
			let at = this.frac;
			if (this.settle)
				this.rate = 1 + (this.rate > 1 ? Math.ceil(at) - at : -at) / n;
			for (let i = 0; i < n; i++) {
				const k = Math.floor(at);
				const t = at - k;
				a[i] = this.cubic(this.l, from + k, t);
				if (b) b[i] = this.cubic(this.r, from + k, t);
				at += this.rate;
			}
			const used = this.settle ? Math.round(at) : Math.floor(at);
			this.frac = this.settle ? 0 : at - used;
			if (this.settle) this.rate = 1;
			this.settle = false;
			this.rd = (from + used) % this.cap;
			this.fill -= used;
			for (let i = 0; i < SLOTS; i++) this.lows[i] -= used - n;
			this.extra = Math.min(Math.max(0, this.extra - (used - n)), MAX_EXTRA);
		}
		this.steer();
		return true;
	}

	private cubic(x: Float32Array, i: number, t: number) {
		const c = this.cap;
		const p = x[(i + c - 1) % c],
			q = x[i % c],
			r = x[(i + 1) % c],
			s = x[(i + 2) % c];
		return (
			q +
			0.5 *
				t *
				(r - p + t * (2 * p - 5 * q + 4 * r - s + t * (3 * (q - r) + s - p)))
		);
	}
}
registerProcessor('pcm-player', PcmPlayer);
