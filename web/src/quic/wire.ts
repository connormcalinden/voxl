// The datagrams that carry video and desktop audio over QUIC, and putting messages back
// together from them. The host's half is src/quic/wire.rs, which describes the format;
// tests/fixtures/quic-wire.json holds both to the same bytes. This runs for every datagram,
// so it allocates little but whole messages, and it holds a bounded amount whatever comes.
import { MAX_SHARDS, recover } from './fec';

/** Bytes before a datagram's shard. */
export const HEAD = 18;
export const MAX_DATAGRAM = 1200;
/** Data shards in every group of a message but the last. */
const GROUP = MAX_SHARDS;
const MAX_GROUPS = 256;
/** A message sent again on a stream isn't cut up, so only this limits it. */
const MAX_RESENT = 32 << 20;
/** Most memory for the unfinished messages of one kind: room for the largest, thrice. */
const MEMORY = 32 << 20;
/** Counted for each unfinished message on top of its bytes. */
const OVERHEAD = 256;

export const Kind = { Video: 1, Audio: 2 } as const;

const KEY = 1;
const PARITY = 2;

export interface Message {
	/** `Kind.Video` or `Kind.Audio`. */
	kind: number;
	seq: number;
	key: boolean;
	/** What the WebSocket would have carried, type byte included. Often part of a bigger
	 * buffer, so mind its `byteOffset`. */
	data: Uint8Array;
}

/** How far message number `a` is after `b`. The numbers wrap. */
export const distance = (a: number, b: number) => (a - b) | 0;

/** What a datagram says about itself. One object is filled in again and again. */
export class Header {
	kind = 0;
	key = false;
	seq = 0;
	/** Number of the message's first group. */
	group = 0;
	/** The shard's place in its group: data shards first, then parity. */
	index = 0;
	/** Data and parity shards in this group. */
	k = 0;
	m = 0;
	/** The group's place in the message. */
	place = 0;
	/** Bytes in the message. */
	total = 0;
	/** Bytes in the shard. */
	size = 0;
	/** Data shards in the message. */
	shards = 0;

	/** Reads a datagram, or a message `resent` on a stream. False if it makes no sense. */
	read(d: Uint8Array, resent = false): boolean {
		if (d.length <= HEAD || d.length > (resent ? MAX_RESENT : MAX_DATAGRAM))
			return false;
		const flags = d[1];
		this.kind = d[0];
		this.key = (flags & KEY) !== 0;
		this.seq = ((d[2] << 24) | (d[3] << 16) | (d[4] << 8) | d[5]) >>> 0;
		const place = (this.place = d[13]);
		this.group =
			(((d[6] << 24) | (d[7] << 16) | (d[8] << 8) | d[9]) - place) >>> 0;
		const index = (this.index = d[10]);
		const k = (this.k = d[11]);
		const m = (this.m = d[12]);
		const total = (this.total =
			((d[14] << 24) | (d[15] << 16) | (d[16] << 8) | d[17]) >>> 0);
		const size = (this.size = d.length - HEAD);
		const shards = (this.shards = Math.ceil(total / size));
		return (
			(this.kind === Kind.Video || this.kind === Kind.Audio) &&
			(flags & ~(KEY | PARITY)) === 0 &&
			((flags & PARITY) !== 0) === index >= k &&
			index < k + m &&
			m <= MAX_SHARDS &&
			// Also rules out an empty message.
			size <= total &&
			shards <= MAX_GROUPS * GROUP &&
			place * GROUP < shards &&
			k === Math.min(GROUP, shards - place * GROUP) &&
			(!resent || shards === 1)
		);
	}
}

/** One message, on its way or remembered so that it isn't taken twice. */
export class Slot {
	seq = 0;
	/** Something of it has come, so the fields below hold. */
	seen = false;
	/** Whole or given up: nothing more is taken in. */
	done = false;
	key = false;

	// For whoever orders the messages.
	/** When one after it came, when its own last datagram did and when it was asked for
	 * again, or -1. */
	late = -1;
	touched = -1;
	asked = -1;
	/** The whole message, until it's handed on. */
	data: Uint8Array | null = null;

	total = 0;
	size = 0;
	shards = 0;
	group = 0;
	/** Datagrams that came, each counted once. */
	got = 0;
	/** Groups that are whole. */
	whole = 0;
	/** Where the data shards go. Not used for a message of a single shard. */
	buf: Uint8Array | null = null;
	/** Parity that came for groups that aren't whole yet. */
	extra: Uint8Array[] = [];
	// For each group: which data and parity shards came, how many, how many parity shards it
	// has (-1: nothing of it came).
	haveData: number[] = [];
	haveParity: number[] = [];
	count: number[] = [];
	m: number[] = [];

	reset(seq: number) {
		this.seq = seq;
		this.seen = this.done = this.key = false;
		this.late = this.touched = this.asked = -1;
		this.data = null;
		this.got = this.whole = 0;
	}

	begin(h: Header) {
		this.seen = true;
		this.key = h.key;
		this.total = h.total;
		this.size = h.size;
		this.shards = h.shards;
		this.group = h.group;
		const groups = Math.ceil(h.shards / GROUP);
		this.haveData.length = this.haveParity.length = 0;
		this.count.length = this.m.length = 0;
		for (let i = 0; i < groups; i++) {
			this.haveData.push(0);
			this.haveParity.push(0);
			this.count.push(0);
			this.m.push(-1);
		}
	}

	/** How many of its datagrams haven't come. Of a group nothing is known about, it takes
	 * the parity to be as in the others. */
	missing(): number {
		if (!this.seen) return 1;
		let sent = this.shards;
		let share = 0;
		for (let i = 0; i < this.m.length; i++)
			if (this.m[i] >= 0) share = Math.max(share, this.m[i] / this.k(i));
		for (let i = 0; i < this.m.length; i++)
			sent += this.m[i] >= 0 ? this.m[i] : Math.ceil(this.k(i) * share);
		return Math.max(0, sent - this.got);
	}

	private k(place: number) {
		return Math.min(GROUP, this.shards - place * GROUP);
	}
}

/** The messages of one kind. */
export class Lane {
	/** The newest message something came of, or -1. */
	newest = -1;
	/** Bytes held for unfinished messages. */
	memory = 0;
	/** Datagrams that came, each counted once, and data shards put back from parity. */
	received = 0;
	recovered = 0;
	private slots: (Slot | undefined)[] = [];

	/** How many messages can be on their way at once, a power of two. */
	readonly window: number;

	constructor(window: number) {
		this.window = window;
	}

	/** The slot of a message, if it is within the window and there is one. */
	peek(seq: number): Slot | null {
		const s = this.slots[seq & (this.window - 1)];
		return s && s.seq === seq ? s : null;
	}

	/** The same, but makes one. Older messages that far back are forgotten. */
	slot(seq: number): Slot {
		const i = seq & (this.window - 1);
		let s = this.slots[i];
		if (s && s.seq === seq) return s;
		if (s) this.close(s);
		else s = this.slots[i] = new Slot();
		s.reset(seq);
		return s;
	}

	/** Lets go of what is held to put a message together. */
	close(s: Slot) {
		if (s.seen && !s.done) this.memory -= cost(s);
		s.done = true;
		s.buf = null;
		s.extra.length = 0;
	}

	/** Takes a datagram in. The message, if this makes it whole. */
	add(h: Header, d: Uint8Array): Uint8Array | null {
		if (this.newest < 0) this.newest = h.seq;
		const ahead = distance(h.seq, this.newest);
		if (ahead <= -this.window) return null;
		if (ahead > 0) this.newest = h.seq;
		const s = this.slot(h.seq);
		if (!s.seen) {
			s.begin(h);
			// Given up already, it is only counted.
			if (!s.done) this.memory += cost(s);
			if (this.memory > MEMORY) this.shrink(s);
		} else if (
			s.key !== h.key ||
			s.total !== h.total ||
			s.size !== h.size ||
			s.group !== h.group
		)
			return null;
		const { place, k, index } = h;
		if (s.m[place] < 0) s.m[place] = h.m;
		// What came first is right.
		else if (s.m[place] !== h.m) return null;
		const parity = index >= k;
		const have = parity ? s.haveParity : s.haveData;
		const bit = 1 << (parity ? index - k : index);
		if (have[place] & bit) return null;
		have[place] |= bit;
		s.got++;
		this.received++;
		if (s.done || s.count[place] === k) return null;

		if (s.shards === 1 && !parity) {
			// Nothing to put together, nor to copy.
			this.close(s);
			return d.subarray(HEAD, HEAD + s.total);
		}
		const { size } = s;
		s.buf ??= new Uint8Array(s.shards * size);
		if (parity) s.extra.push(d);
		else s.buf.set(d.subarray(HEAD), (place * GROUP + index) * size);
		if (++s.count[place] < k) return null;
		if (s.extra.length) this.fill(s, place, k);
		if (++s.whole < s.m.length) return null;
		const { buf } = s;
		this.close(s);
		return buf.length === s.total ? buf : buf.subarray(0, s.total);
	}

	/** Puts back the data shards a group lacks. */
	private fill(s: Slot, place: number, k: number) {
		const mine = s.extra.filter((d) => d[13] === place);
		if (!mine.length) return;
		const { size } = s;
		const rows = mine.map((d) => d[10] - k);
		const at = place * GROUP * size;
		this.recovered += Math.max(
			0,
			recover(s.haveData[place], k, mine, rows, HEAD, size, s.buf!, at)
		);
		s.extra = s.extra.filter((d) => d[13] !== place);
	}

	/** Gives up the oldest unfinished messages, but not `keep`. */
	private shrink(keep: Slot) {
		for (let i = this.window - 1; i >= 0 && this.memory > MEMORY; i--) {
			const s = this.peek((this.newest - i) >>> 0);
			if (s && s !== keep && s.seen && !s.done) this.close(s);
		}
	}
}

/** What a message may come to hold: its data, and as much parity. */
const cost = (s: Slot) => OVERHEAD + 2 * s.shards * s.size;

/**
 * Puts datagrams back together, in whatever order and however often they come. Each message
 * comes out once, as soon as enough of it is there: not in order, and not at all if too much
 * was lost. It keeps the datagrams it is given, so their buffers mustn't be used again.
 */
export class Joiner {
	readonly video: Lane;
	readonly audio: Lane;
	private h = new Header();

	constructor(window = 64) {
		this.video = new Lane(window);
		this.audio = new Lane(window);
	}

	push(d: Uint8Array): Message | null {
		const { h } = this;
		if (!h.read(d)) return null;
		const data = (h.kind === Kind.Video ? this.video : this.audio).add(h, d);
		return data && { kind: h.kind, seq: h.seq, key: h.key, data };
	}
}
