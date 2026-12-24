// Between the datagrams and the decoders: hands video on strictly in order, asks once for
// what doesn't come, and goes on from a keyframe if that fails. Desktop audio goes on
// without what is lost. It knows no clock: every call says what time it is, and `due` when
// to call `tick`.
import { VIDEO_HEADER_BYTES } from '../protocol';
import { distance, HEAD, Header, Kind, Lane, type Slot } from './wire';

export interface OrderOut {
	/** The next video message, as the WebSocket would carry it. */
	video(data: Uint8Array): void;
	audio(data: Uint8Array): void;
	/** A text command for the WebSocket: `qn` or `qf`. */
	send(command: string): void;
	/** Video can't go on without a keyframe. */
	keyframe(): void;
}

/** Messages on their way at once. */
const VIDEO_WINDOW = 1024;
const AUDIO_WINDOW = 64;
/** A message this far ahead belongs to an epoch the host has yet to announce: they are
 * twice this apart at least (EPOCH_GAP in src/quic/sender.rs). */
const FAR = 1 << 15;
/** Datagrams kept for that epoch: some 10 MB. */
const MOST_EARLY = 8192;
/** Whole messages waiting for an earlier one, bytes. */
const MOST_HELD = 64 << 20;
/** While waiting for a keyframe, how many messages back it may still turn up. */
const LOOK_BACK = 128;
const FEEDBACK_MS = 50;
/** The time between requests for a keyframe that doesn't come. */
const KEYFRAME_MS = 500;
/** A call this late means the thread was busy, and that datagrams are waiting. */
const BUSY_MS = 10;
const CATCH_UP_MS = 4;

const NEVER = Infinity;

export class Orderer {
	/** Since the start, for the statistics. `lost` counts datagrams that parity or another
	 * try made up for as well. */
	readonly totals = {
		received: 0,
		lost: 0,
		recovered: 0,
		/** Datagrams that made no sense. */
		bad: 0,
		/** Messages asked for again, and video messages given up. */
		asked: 0,
		gaveUp: 0,
	};

	private h = new Header();
	private last = -NEVER;
	/** Nothing is done before then, and whether that was put off already. */
	private hold = -NEVER;
	private waited = false;
	private rtt = 50;
	private jitter = 5;
	private measured = false;

	private v = new Lane(VIDEO_WINDOW);
	/** The host sends video this way. */
	private on = false;
	/**
	 * run: `next` is handed on next. key: so is `next`, a keyframe after a break, unless an
	 * earlier one from `floor` on turns up first. lost: no keyframe has been seen since `floor`.
	 */
	private state: 'run' | 'key' | 'lost' = 'run';
	private next = 0;
	private floor = 0;
	/** The newest video message something came of or that must exist. */
	private highest = -1;
	/** Everything before it has been let go. */
	private base = 0;
	/** Whole messages held, bytes. */
	private held = 0;
	/** Datagrams of an epoch still to be announced. */
	private early: Uint8Array[] = [];
	/** Stripes that need a keyframe before they can go on, and how many do. */
	private needs = new Uint8Array(256).fill(1);
	private lacking = 1;
	private stripes = 0;

	private a = new Lane(AUDIO_WINDOW);
	private aNext = -1;
	private aHighest = -1;

	// When something is to be done, and up to where lost datagrams have been counted.
	private videoAt = NEVER;
	private audioAt = NEVER;
	private feedbackAt = NEVER;
	private keyAt = NEVER;
	private vCounted = 0;
	private aCounted = 0;
	private told = { received: 0, lost: 0, recovered: 0 };

	private keySeen = -NEVER;
	private keyAsked = -NEVER;
	/** Requests since video last ran. */
	private tries = 0;

	private out: OrderOut;

	constructor(out: OrderOut) {
		this.out = out;
	}

	/** When to call `tick` next, Infinity if there is nothing to wait for. Changes with
	 * every call. */
	get due(): number {
		const at = Math.min(
			this.videoAt,
			this.audioAt,
			this.feedbackAt,
			this.keyAt
		);
		return Math.max(at, this.hold);
	}

	/** The round trip, ms, and how much it varies if that's known. */
	setRtt(rtt: number, jitter?: number) {
		if (!(rtt >= 0)) return;
		rtt = Math.min(rtt, 2000);
		if (jitter !== undefined && jitter >= 0) {
			this.rtt = rtt;
			this.jitter = Math.min(jitter, 500);
		} else if (!this.measured) {
			this.rtt = rtt;
			this.jitter = rtt / 4;
		} else {
			// As TCP does it (RFC 6298).
			this.jitter += (Math.abs(rtt - this.rtt) - this.jitter) / 4;
			this.rtt += (rtt - this.rtt) / 8;
		}
		this.measured = true;
	}

	/** Video comes this way from message `seq` on (`quicEpoch`): a keyframe. */
	epoch(seq: number, now: number) {
		this.last = now;
		this.letGo((this.highest + 1) >>> 0);
		// Numbers aren't used twice, but a host that did would find them all taken.
		if (this.v.newest >= 0 && distance(seq, this.v.newest) <= 0)
			this.v = this.renew(this.v);
		this.on = true;
		this.state = 'run';
		this.next = this.floor = this.base = this.vCounted = seq;
		this.highest = (seq - 1) >>> 0;
		this.breakStripes();
		this.stripes = 0;
		this.lacking = 1;
		this.tries = 0;
		this.videoAt = NEVER;
		this.keyAt = now + KEYFRAME_MS;
		const { early } = this;
		this.early = [];
		if (early.length && this.feedbackAt === NEVER)
			this.feedbackAt = now + FEEDBACK_MS;
		for (const d of early) {
			// Those of an epoch that never got its turn are too old.
			if (this.h.read(d) && distance(this.h.seq, seq) >= 0)
				this.takeVideo(d, now);
		}
		if (now >= this.due) this.tick(now);
	}

	/** Video comes over the WebSocket again, or the size is about to change. What is still
	 * missing no longer matters, and what comes is kept for the next epoch or dropped. */
	stopVideo() {
		this.letGo((this.highest + 1) >>> 0);
		this.on = false;
		this.videoAt = this.keyAt = NEVER;
	}

	/** Lets go of everything: the connection is gone. */
	clear() {
		this.stopVideo();
		this.early = [];
		this.v = this.renew(this.v);
		this.a = this.renew(this.a);
		this.highest = this.aNext = this.aHighest = -1;
		this.audioAt = this.feedbackAt = NEVER;
	}

	/** An empty lane in place of `old`, whose counts go on. */
	private renew(old: Lane) {
		const lane = new Lane(old.window);
		lane.received = old.received;
		lane.recovered = old.recovered;
		return lane;
	}

	/** A datagram. Its buffer is kept, so it mustn't be used again. */
	datagram(d: Uint8Array, now: number) {
		if (!this.h.read(d)) this.totals.bad++;
		else {
			if (this.feedbackAt === NEVER) this.feedbackAt = now + FEEDBACK_MS;
			if (this.h.kind === Kind.Video) this.takeVideo(d, now);
			else this.takeAudio(d, now);
		}
		if (now >= this.due) this.tick(now);
		else this.last = now;
	}

	/** A whole message the host sent again on a stream, after the same header. */
	resent(d: Uint8Array, now: number) {
		const { h } = this;
		if (!h.read(d, true) || h.kind !== Kind.Video) this.totals.bad++;
		else if (this.on) {
			const ahead = distance(h.seq, this.lowest());
			const s =
				ahead >= 0 && distance(h.seq, this.highest) <= 0
					? this.v.slot(h.seq)
					: null;
			if (s && !s.data) {
				// What came of it before stays counted.
				this.v.close(s);
				s.key = h.key;
				this.whole(s, d.subarray(HEAD), now);
			}
		}
		if (now >= this.due) this.tick(now);
		else this.last = now;
	}

	/** Does what is due. Does no harm at any other time. */
	tick(now: number) {
		const busy = now > this.due + BUSY_MS && now > this.last + BUSY_MS;
		this.last = now;
		if (now < this.due) return;
		if (busy && !this.waited) {
			// What seems missing may be in the browser's queue: read that first.
			this.hold = now + CATCH_UP_MS;
			this.waited = true;
			return;
		}
		this.waited = false;
		if (now >= this.videoAt) this.checkVideo(now);
		if (now >= this.audioAt) this.checkAudio(now);
		if (now >= this.feedbackAt) this.report(now);
		if (now >= this.keyAt) {
			this.keyAsked = now;
			this.keyAt = now + KEYFRAME_MS * 2 ** Math.min(this.tries++, 4);
			this.out.keyframe();
		}
	}

	/** How long after a later one came to ask for a message. */
	private patience() {
		return Math.max(12, this.rtt / 2 + this.jitter);
	}

	/** How long after that to give it up. */
	private limit() {
		return Math.max(60, 2 * this.rtt);
	}

	/** The first video message that is still of use. */
	private lowest() {
		return this.state === 'run' ? this.next : this.floor;
	}

	private takeVideo(d: Uint8Array, now: number) {
		const { h, v } = this;
		let ahead = distance(h.seq, this.lowest());
		if (!this.on || ahead >= FAR) {
			// Before the first epoch there is nothing to compare with.
			const old = this.highest >= 0 && ahead < FAR;
			if (!old && this.early.length < MOST_EARLY) this.early.push(d);
			return;
		}
		if (ahead >= VIDEO_WINDOW) {
			// Hopelessly behind.
			this.skipTo((h.seq - LOOK_BACK) >>> 0, now);
			ahead = LOOK_BACK;
		}
		const newer = distance(h.seq, this.highest);
		if (ahead >= 0 && newer > 0) {
			this.overtaken(v, newer, ahead, now);
			this.highest = h.seq;
			this.videoAt = Math.min(this.videoAt, now + this.patience());
			if (this.state === 'lost' && ahead > LOOK_BACK)
				this.floor = this.letGo((h.seq - LOOK_BACK) >>> 0);
		}
		if (ahead < 0) {
			// Too late, but it wasn't lost.
			if (v.peek(h.seq)) v.add(h, d);
			return;
		}
		const data = v.add(h, d);
		const s = v.peek(h.seq)!;
		s.touched = now;
		if (h.key) this.sawKey(h.seq, now);
		if (data) this.whole(s, data, now);
	}

	/** Message `h.seq` is the newest by `newer`. Those before it are late from now on, and
	 * of the last `ahead`, which are still of use, also any that nothing came of. */
	private overtaken(lane: Lane, newer: number, ahead: number, now: number) {
		for (let i = Math.min(newer, lane.window - 1); i > 0; i--) {
			const seq = (this.h.seq - i) >>> 0;
			const s = i <= ahead ? lane.slot(seq) : lane.peek(seq);
			if (s && s.late < 0) s.late = now;
		}
	}

	private whole(s: Slot, data: Uint8Array, now: number) {
		s.data = data;
		this.held += data.length;
		if (s.key) this.sawKey(s.seq, now);
		this.pump(now);
		if (this.held > MOST_HELD) this.giveUp(now);
	}

	/** Something of a keyframe came: after a break, video goes on from the first one. */
	private sawKey(seq: number, now: number) {
		this.keySeen = now;
		if (this.keyAt < NEVER)
			this.keyAt = Math.max(this.keyAt, now + KEYFRAME_MS);
		if (this.state === 'run') return;
		if (this.state === 'key' && distance(seq, this.next) >= 0) return;
		this.state = 'key';
		this.next = seq;
		this.videoAt = Math.min(this.videoAt, now + this.patience());
	}

	/** Hands on what can be. */
	private pump(now: number) {
		while (this.on && this.state !== 'lost') {
			const s = this.v.peek(this.next);
			if (!s?.data) {
				// Its time may have run out while it waited for its turn.
				if (s && s.asked >= 0) this.videoAt = Math.min(this.videoAt, now);
				return;
			}
			const { data } = s;
			const video = data.length >= VIDEO_HEADER_BYTES;
			const stripe = video ? data[10] : 0;
			const stripes = video ? data[11] || 1 : 1;
			if (this.state === 'key') {
				this.state = 'run';
				// The keyframe of the whole screen began with the stripes above this one.
				const first = (this.next - stripe) >>> 0;
				const rest =
					stripe > 0 &&
					stripes === data[12] &&
					distance(first, this.floor) >= 0;
				if (rest) {
					for (let i = 1; i <= stripe; i++) {
						const t = this.v.slot((this.next - i) >>> 0);
						if (t.late < 0) t.late = now;
					}
					this.next = first;
					this.videoAt = Math.min(this.videoAt, now);
				}
				this.letGo(this.next);
				if (rest) continue;
			}
			this.next = (this.next + 1) >>> 0;
			this.letGo(this.next);
			if (stripes !== this.stripes) {
				this.breakStripes();
				this.stripes = this.lacking = stripes;
			}
			if (this.needs[stripe]) {
				if (!s.key) {
					// It builds on a picture that never came.
					this.wantKey(now);
					continue;
				}
				this.needs[stripe] = 0;
				if (--this.lacking <= 0) {
					this.keyAt = NEVER;
					this.tries = 0;
				}
			}
			this.out.video(data);
		}
	}

	/** Forgets what is held of messages before `seq`, which it returns. */
	private letGo(seq: number) {
		const n = distance(seq, this.base);
		// Nothing is held beyond the window.
		for (let i = 0; i < Math.min(n, VIDEO_WINDOW); i++) {
			const s = this.v.peek((this.base + i) >>> 0);
			if (!s) continue;
			if (s.data) this.held -= s.data.length;
			s.data = null;
			this.v.close(s);
		}
		if (n > 0) this.base = seq;
		return seq;
	}

	private breakStripes() {
		this.needs.fill(1);
		this.lacking = this.stripes || 1;
	}

	private giveUp(now: number) {
		this.totals.gaveUp++;
		const last = this.state === 'lost' ? this.highest : this.next;
		this.skipTo((last + 1) >>> 0, now);
		this.pump(now);
	}

	/** Goes on from the first keyframe at `floor` or after it. */
	private skipTo(floor: number, now: number) {
		this.floor = this.letGo(floor);
		this.state = 'lost';
		this.breakStripes();
		for (let i = 0; i <= distance(this.highest, floor); i++) {
			const seq = (floor + i) >>> 0;
			const s = this.v.peek(seq);
			if (!s?.key || (!s.data && s.done)) continue;
			this.state = 'key';
			this.next = seq;
			this.videoAt = now;
			// It is on its way. Ask only if it doesn't get here.
			this.keyAt = Math.max(this.keySeen, this.keyAsked) + KEYFRAME_MS;
			return;
		}
		this.videoAt = NEVER;
		this.wantKey(now);
	}

	/** Asks for a keyframe, now unless that was done just before. */
	private wantKey(now: number) {
		const gap = this.tries ? KEYFRAME_MS : Math.max(100, 2 * this.rtt);
		this.keyAt = Math.min(this.keyAt, Math.max(now, this.keyAsked + gap));
	}

	/** Asks for late messages, and gives up on the one everything waits for. */
	private checkVideo(now: number) {
		const patience = this.patience();
		const limit = this.limit();
		this.videoAt = NEVER;
		if (!this.on || this.state === 'lost') return;
		let at = NEVER;
		for (let i = 0; i <= distance(this.highest, this.next); i++) {
			const s = this.v.slot((this.next + i) >>> 0);
			if (s.data) continue;
			// Nothing may follow the last message for a long time.
			if (s.late < 0 && s.touched >= 0 && now >= s.touched + patience)
				s.late = s.touched;
			const from = s.late < 0 ? s.touched : s.late;
			if (s.asked < 0) {
				if (now < from + patience) {
					at = Math.min(at, from + patience);
					continue;
				}
				s.asked = now;
				this.totals.asked++;
				this.out.send(`qn,${s.seq}`);
			}
			// The host sends a large one again as datagrams, which takes longer: don't give up
			// what is still coming in.
			const end = Math.max(
				s.asked + limit,
				Math.min(s.touched + patience, s.asked + 2 * limit)
			);
			if (now < end) at = Math.min(at, end);
			else if (!i) {
				this.giveUp(now);
				// It may be another one's turn now.
				if (this.videoAt <= now) this.checkVideo(now);
				return;
			}
		}
		this.videoAt = Math.min(this.videoAt, at);
	}

	private takeAudio(d: Uint8Array, now: number) {
		const { h, a } = this;
		if (this.aNext < 0) {
			this.aNext = this.aCounted = h.seq;
			this.aHighest = (h.seq - 1) >>> 0;
		}
		let ahead = distance(h.seq, this.aNext);
		if (ahead >= AUDIO_WINDOW) {
			this.aNext = h.seq;
			ahead = 0;
		}
		const newer = distance(h.seq, this.aHighest);
		if (newer > 0) {
			this.overtaken(a, newer, ahead, now);
			this.aHighest = h.seq;
		}
		if (ahead < 0) {
			if (a.peek(h.seq)) a.add(h, d);
			return;
		}
		const data = a.add(h, d);
		if (data) {
			a.peek(h.seq)!.data = data;
			this.playAudio();
		}
		if (distance(this.aHighest, this.aNext) >= 0) this.audioAt = this.wait();
	}

	private playAudio() {
		for (;;) {
			const s = this.a.peek(this.aNext);
			if (!s?.data) return;
			const { data } = s;
			s.data = null;
			this.aNext = (this.aNext + 1) >>> 0;
			this.audioAt = NEVER;
			this.out.audio(data);
		}
	}

	/** Until when to wait for the next audio message: it may only have been overtaken. */
	private wait() {
		const s = this.a.peek(this.aNext);
		if (!s || s.late < 0) return NEVER;
		return s.late + Math.min(20, Math.max(5, this.jitter));
	}

	private checkAudio(now: number) {
		this.audioAt = NEVER;
		while (distance(this.aHighest, this.aNext) >= 0) {
			this.audioAt = this.wait();
			if (now < this.audioAt || this.audioAt === NEVER) return;
			const s = this.a.peek(this.aNext);
			if (s) this.a.close(s);
			this.aNext = (this.aNext + 1) >>> 0;
			this.audioAt = NEVER;
			this.playAudio();
		}
	}

	/** Counts the datagrams that must be lost by now. Returns up to where. */
	private count(lane: Lane, from: number, to: number, now: number) {
		const behind = distance(to, from);
		// Older ones have been forgotten.
		if (behind >= lane.window) from = (to - lane.window + 1) >>> 0;
		const patience = this.patience();
		while (distance(to, from) >= 0) {
			const s = lane.peek(from);
			if (s) {
				if (s.late < 0 || now < s.late + patience) break;
				this.totals.lost += s.missing();
			}
			from = (from + 1) >>> 0;
		}
		return from;
	}

	private report(now: number) {
		const { totals, told, v, a } = this;
		if (this.highest >= 0)
			this.vCounted = this.count(v, this.vCounted, this.highest, now);
		if (this.aNext >= 0)
			this.aCounted = this.count(a, this.aCounted, this.aHighest, now);
		const received = v.received + a.received - told.received;
		const recovered = v.recovered + a.recovered - told.recovered;
		const lost = totals.lost - told.lost;
		told.received += received;
		told.recovered += recovered;
		told.lost += lost;
		totals.received += received;
		totals.recovered += recovered;
		// Nothing came and nothing is missing: quiet until something does.
		if (!received && !recovered && !lost) {
			this.feedbackAt = NEVER;
			return;
		}
		this.feedbackAt = now + FEEDBACK_MS;
		const highest = Math.max(this.highest, 0);
		this.out.send(`qf,${highest},${received},${lost},${recovered}`);
	}
}
