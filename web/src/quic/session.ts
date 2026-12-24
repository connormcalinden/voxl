// When the second connection is tried, used and given up. The WebSocket carries on
// throughout: the host moves video over, and back, only at a keyframe.
import { Orderer } from './order';
import { permission, reachable } from './reach';
import type { Reach } from './reach';
import { connectQuic, DIAL_LIMIT, quicSupported } from './transport';
import type { QuicLink, QuicOffer } from './transport';
import { distance, Kind } from './wire';

/** What the worker does for it. */
interface Out {
	/** The host name of the WebSocket, and so of the page. */
	host(): string;
	/** A text command for the WebSocket. */
	send(command: string): void;
	video(data: Uint8Array): void;
	audio(data: Uint8Array): void;
	keyframe(): void;
	log(s: string): void;
}

/** Until the next try after a failure, ms; the last one from then on. */
const RETRY = [30_000, 300_000];
/** A link that lasted this long worked: count failures from the start again. */
const WORKED = 60_000;
/** Silence while the host sends, before going back to the WebSocket. */
const SILENCE = 1000;
/** The same, before asking for the picture again: the last frame may be what got lost, and
 * with nothing after it nobody would notice. */
const LAST_LOST = 300;
const CHECK = 100;
/** The user has a question of the browser's to answer first. */
const ASKED_LIMIT = 25_000;

export function quicSession(out: Out) {
	/** The setting. */
	let wanted = true;
	/** The user has let this page reach the host's own addresses, and it did. */
	let trusted = false;
	/** The next try may make the browser ask: the user has just pressed the button. */
	let mayAsk = false;
	let blocked: Reach['blocked'];

	/** There is a WebSocket that has said hello. */
	let live = false;
	let link: QuicLink | null = null;
	let order: Orderer | null = null;
	let up = false;
	let since = 0;
	let failures = 0;
	let retry: ReturnType<typeof setTimeout> | undefined;
	let rtt = 0;
	/** This host has offered a connection. */
	let offers = false;
	let complained = false;
	/** Tells an offer apart from a later one while it waits for an answer. */
	let round = 0;

	// What there is to know about silence.
	let heard = 0;
	let highest: number | null = null;
	/** The newest video message the host has sent, as far as it says. */
	let sentSeq: number | null = null;
	let behind = 0;
	let nudged = false;
	let checked = 0;
	let watch: ReturnType<typeof setInterval> | undefined;

	let timer: ReturnType<typeof setTimeout> | undefined;
	let timerAt = Infinity;

	let told = { received: 0, lost: 0 };

	/** Wakes the orderer when it wants to be. A timer that comes too early does no harm, so
	 * most datagrams need no new one. */
	function arm(now: number) {
		const due = order?.due ?? Infinity;
		if (due >= timerAt) return;
		clearTimeout(timer);
		timerAt = due;
		timer = setTimeout(
			() => {
				timerAt = Infinity;
				if (!order) return;
				const at = performance.now();
				order.tick(at);
				arm(at);
			},
			Math.max(0, due - now)
		);
	}

	function drop() {
		round++;
		link?.close();
		link = null;
		order?.clear();
		order = null;
		up = false;
		sentSeq = null;
		if (watch) clearInterval(watch);
		watch = undefined;
		if (timer) clearTimeout(timer);
		timer = undefined;
		timerAt = Infinity;
	}

	/** Asks the host for an offer. One without QUIC says nothing. */
	function ask() {
		clearTimeout(retry);
		if (live && wanted && !link && quicSupported()) out.send('qt,1');
	}

	function failed(why?: string) {
		if (up && performance.now() - since > WORKED) failures = 0;
		if (why) out.log('QUIC: ' + why);
		else if (!complained) {
			// Behind a proxy that is how it always is.
			complained = true;
			out.log('QUIC: the host did not answer; staying on the WebSocket');
		}
		if (link?.claimed()) out.send('qt,0');
		drop();
		const wait = RETRY[Math.min(failures++, RETRY.length - 1)];
		clearTimeout(retry);
		retry = setTimeout(ask, wait);
	}

	function message(d: Uint8Array, resent: boolean) {
		if (!order) return;
		const now = performance.now();
		heard = now;
		if (resent) order.resent(d, now);
		else {
			if (d[0] === Kind.Video && d.length > 5) {
				const seq = ((d[2] << 24) | (d[3] << 16) | (d[4] << 8) | d[5]) >>> 0;
				if (highest === null || distance(seq, highest) > 0) highest = seq;
			}
			order.datagram(d, now);
		}
		arm(now);
	}

	/** The host says it has sent message `seq`. */
	function expect(seq: number) {
		if (sentSeq === null || distance(seq, sentSeq) > 0) sentSeq = seq;
		check();
	}

	function check() {
		const now = performance.now();
		// This thread was busy: what came meanwhile hasn't been read.
		if (now - checked > CHECK * 3) behind = now;
		checked = now;
		if (
			sentSeq === null ||
			(highest !== null && distance(highest, sentSeq) >= 0)
		) {
			behind = 0;
			nudged = false;
			return;
		}
		behind ||= now;
		const silent = now - Math.max(behind, heard);
		if (silent >= SILENCE) failed('nothing arrives any more');
		else if (silent >= LAST_LOST && !nudged) {
			nudged = true;
			out.keyframe();
		}
	}

	async function offered(offer: QuicOffer) {
		if (!live || !wanted || up || !quicSupported()) return;
		offers = true;
		clearTimeout(retry);
		drop();
		const mine = round;
		const asking = mayAsk;
		mayAsk = false;
		const { hosts, blocked: reason } = await reachable(
			out.host(),
			offer.addrs,
			trusted || asking
		);
		if (mine !== round) return;
		blocked = reason;
		const mineLink = (link = connectQuic(
			{ ...offer, hosts, limit: asking ? ASKED_LIMIT : DIAL_LIMIT },
			message,
			failed
		));
		order = new Orderer({
			video: out.video,
			audio: out.audio,
			send: out.send,
			keyframe: out.keyframe,
		});
		if (rtt) order.setRtt(rtt);
		told = { received: 0, lost: 0 };
		highest = sentSeq = null;
		behind = 0;
		const open = await mineLink.opened;
		if (mine !== round) return;
		if (!open) {
			// Asking didn't help, or the browser would ask again out of the blue.
			trusted = false;
			return failed();
		}
		up = true;
		since = checked = performance.now();
		watch = setInterval(check, CHECK);
		// Some browsers can't tell that there was nothing to ask, as when the page came from
		// the local network by a proxy. Next time needs no click.
		if (asking && (await permission()) === 'prompt') trusted = true;
	}

	return {
		/** A hello has come: the first of a WebSocket, or the picture's size changes. */
		hello() {
			const first = !live;
			live = true;
			order?.stopVideo();
			sentSeq = null;
			if (first) ask();
		},
		offer(m: QuicOffer) {
			offered(m).catch((e) => failed(String(e)));
		},
		/** From here on video comes over QUIC, starting with message `seq`. */
		epoch(seq: number) {
			if (!order) return;
			const now = performance.now();
			// Any of an epoch before this one say nothing about it.
			if (highest !== null && distance(highest, seq) < 0) highest = null;
			sentSeq = null;
			order.epoch(seq, now);
			arm(now);
			expect(seq);
		},
		/** Video has come over the WebSocket, which ends any over QUIC. */
		websocket() {
			if (sentSeq === null) return;
			order?.stopVideo();
			sentSeq = null;
		},
		/** The host's ping. `sent`: the last video message it sent over QUIC. */
		ping(ms: number | undefined, sent: number | null | undefined) {
			if (ms) {
				rtt = ms;
				order?.setRtt(ms);
			}
			if (up && sentSeq !== null && typeof sent === 'number') expect(sent);
		},
		/** The setting, and whether the browser may ask the user for this. */
		allow(on: boolean, trust: boolean, now: boolean) {
			trusted = trust;
			mayAsk = now;
			const was = wanted;
			wanted = on;
			if (!on) {
				clearTimeout(retry);
				blocked = undefined;
				if (link?.claimed()) out.send('qt,0');
				drop();
			} else if (now || !was) {
				if (up) return;
				drop();
				failures = 0;
				ask();
				// The host leaves out an offer that comes too soon after another.
				if (live) retry = setTimeout(ask, 1200);
			}
		},
		/** The WebSocket is gone, and with it the host's reason to send. */
		reset() {
			live = offers = false;
			failures = 0;
			rtt = 0;
			clearTimeout(retry);
			drop();
		},
		stats() {
			const t = order?.totals;
			const received = (t?.received ?? 0) - told.received;
			const lost = (t?.lost ?? 0) - told.lost;
			told = { received: t?.received ?? 0, lost: t?.lost ?? 0 };
			const on = up && sentSeq !== null;
			return {
				transport: on ? ('quic' as const) : ('websocket' as const),
				lossPct: on ? (100 * lost) / Math.max(1, received + lost) : undefined,
				recovered: on ? t?.recovered : undefined,
				direct:
					quicSupported() && (offers || !wanted)
						? { blocked, trusted }
						: undefined,
			};
		},
	};
}
