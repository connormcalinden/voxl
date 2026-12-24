// Where each frame's delay comes from: the host, the network, the decoder or this page.
// The host's clock can't be compared with this one, so the network's part is an estimate:
// half the round trip, plus how long the frame was visibly held up on the way.

/** Milliseconds: the typical frame, and the one that only 5% are slower than. */
export interface Part {
	p50: number;
	p95: number;
}

export interface DelayReport {
	/** From the change on the desktop until its frame was sent. */
	host: Part;
	/** Estimated. */
	network: Part;
	/** From the whole frame's arrival until all of it was decoded. */
	decode: Part;
	/** Until it was handed to the canvas or video track. */
	display: Part;
	total: Part;
}

/** Frames remembered, by the low bits of their id. */
const SLOTS = 2048;
/** A report covers this long, ms. */
const WINDOW = 10_000;
/** With fewer frames, one of them alone would be the p95. */
const ENOUGH = 20;
/** Round trips remembered: the host measures two a second. */
const TRIPS = 20;
/** A host's time beyond this isn't one (a debug mode sends the time of day), ms. */
const MAX_HOST = 60_000;
/** The host may capture a little early. */
const EARLY = 0.95;
const DEFAULT_RATE = 60;

function part(values: Float64Array, n: number): Part {
	const v = values.subarray(0, n);
	v.sort();
	return { p50: v[Math.ceil(n * 0.5) - 1], p95: v[Math.ceil(n * 0.95) - 1] };
}

export function frameTiming() {
	const ids = new Float64Array(SLOTS).fill(-1);
	const host = new Float64Array(SLOTS);
	const arrival = new Float64Array(SLOTS);
	/** 0 until it happens. */
	const decode = new Float64Array(SLOTS);
	const show = new Float64Array(SLOTS);
	const trips = new Float64Array(TRIPS);
	let tripCount = 0;
	let newest = -1;
	/** The time of the last call. */
	let clock = 0;
	/** The shortest time between frames the host aims for, ms. */
	let pace = 1000 / DEFAULT_RATE;
	// For the report: host, network, decode, display, total.
	const sums = Array.from({ length: 5 }, () => new Float64Array(SLOTS));

	/** Another connection, picture or decoder: what came before says nothing about it. */
	function reset() {
		ids.fill(-1);
		newest = -1;
		tripCount = 0;
	}

	/** The host's most frames per second, and what this viewer asked for (0: nothing). */
	function rate(max: number | undefined, asked: number) {
		const fps = Math.min(max || DEFAULT_RATE, asked || Infinity);
		if (!(fps > 0) || pace === 1000 / fps) return;
		pace = 1000 / fps;
		reset();
	}

	/** All of a frame is here. */
	function arrived(id: number, pipeMs: number, now: number) {
		clock = now;
		// Ids only go up (and wrap at 32 bits), except when a host starts again.
		if (newest >= 0 && ((id - newest) | 0) <= 0) reset();
		newest = id;
		const s = id & (SLOTS - 1);
		ids[s] = id;
		host[s] = pipeMs;
		arrival[s] = now;
		decode[s] = show[s] = 0;
	}

	/** One of its stripes is decoded; the last call counts. */
	function decoded(id: number, now: number) {
		clock = now;
		const s = id & (SLOTS - 1);
		if (ids[s] === id) decode[s] = now;
	}

	/** One of its stripes was handed over; the last call counts. */
	function shown(id: number, now: number) {
		clock = now;
		const s = id & (SLOTS - 1);
		if (ids[s] === id) show[s] = now;
	}

	/** A round trip as the host measured it. */
	function rtt(ms: number) {
		if (ms > 0) trips[tripCount++ % TRIPS] = ms;
	}

	/** Calls `f` with the slot of each frame in the window, newest first. */
	function each(now: number, f: (slot: number) => void) {
		if (newest < 0) return;
		for (let i = 0; i < SLOTS; i++) {
			const id = (newest - i) >>> 0;
			const s = id & (SLOTS - 1);
			// Exact patches take ids too, and some frames were for other viewers only.
			if (ids[s] !== id) continue;
			if (now - arrival[s] > WINDOW) return;
			f(s);
		}
	}

	/** The time between frames while the picture moves. */
	function steadyPace(now: number): number {
		const gaps = sums[0];
		let after = -1;
		let span = 0;
		let n = 0;
		each(now, (s) => {
			const gap = after < 0 ? Infinity : arrival[after] - arrival[s];
			after = s;
			if (gap >= pace * 4) return;
			span += gap;
			gaps[n++] = gap;
		});
		if (!n) return pace * EARLY;
		// Shorter than `pace` if another viewer asked for more frames. Frames that come in
		// pairs upset the median, long waits the average, and both make it too short.
		return Math.min(pace, Math.max(span / n, part(gaps, n).p50)) * EARLY;
	}

	/** Undefined with too little to go by: a still or paused picture, or a new connection. */
	function report(now = clock): DelayReport | undefined {
		if (!tripCount) return;
		// The shortest one: the others waited behind frames, which is counted below.
		let trip = Infinity;
		for (let i = 0; i < Math.min(tripCount, TRIPS); i++)
			trip = Math.min(trip, trips[i]);
		const gap = steadyPace(now);
		// Frames that come closer together than they were made waited for something on the
		// way: each at least as long as the next one did, plus what is missing from the gap.
		// (A long gap alone may just be a still picture.) Reckoned both from the changes on
		// the desktop, which may be closer together, and from the arrivals, where a frame
		// that took longer to encode looks late. Only a real wait shows in both.
		let after = -1;
		let byChange = 0;
		let byArrival = 0;
		let n = 0;
		each(now, (s) => {
			if (after >= 0) {
				const d = arrival[after] - arrival[s];
				byArrival = Math.max(0, byArrival + gap - d);
				byChange = Math.max(0, byChange + gap - d + host[after] - host[s]);
			}
			after = s;
			if (!show[s] || !decode[s] || host[s] > MAX_HOST) return;
			const network = trip / 2 + Math.min(byChange, byArrival);
			const decoding = Math.max(0, decode[s] - arrival[s]);
			const display = Math.max(0, show[s] - decode[s]);
			sums[0][n] = host[s];
			sums[1][n] = network;
			sums[2][n] = decoding;
			sums[3][n] = display;
			sums[4][n] = host[s] + network + decoding + display;
			n++;
		});
		if (n < ENOUGH) return;
		return {
			host: part(sums[0], n),
			network: part(sums[1], n),
			decode: part(sums[2], n),
			display: part(sums[3], n),
			total: part(sums[4], n),
		};
	}

	return { arrived, decoded, shown, rtt, rate, reset, report };
}
