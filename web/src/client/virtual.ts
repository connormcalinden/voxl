// "Match this window": the Mac gets an extra display with exactly this window's shape and
// sharpness, and streams that one. Asked for only from the display picker, then kept in step
// with the window, and asked for again after a reconnect: switching displays closes every
// viewer's connection. A new page starts without it.
import { cmd } from '../protocol';
import type { Hello } from '../protocol';
import type { App } from './app';
import { el } from './app';

/** The host waits as long again before it acts. */
const DEBOUNCE_MS = 250;
/** Creating a display and switching to it takes a few seconds at most. */
const ANSWER_MS = 25_000;
const ERROR_MS = 6000;
/** Connections that ask without ever getting the display. */
const TRIES = 3;
/** The host's limits, in points. */
const MIN = [640, 480];
const MAX = [3840, 2400];

/**
 * The display whose pixels are this window's: points and HiDPI. A Mac draws at 1x or 2x only,
 * so in between take the nearer one and fit the points to it.
 */
export function matching(width: number, height: number, dpr: number) {
	const hidpi = dpr >= 1.5;
	const scale = dpr / (hidpi ? 2 : 1);
	let [w, h] = [width * scale, height * scale];
	// Past the limits keep the shape; only a very long, thin window can't.
	const grow = Math.max(1, MIN[0] / w, MIN[1] / h);
	const fit = Math.min(grow, MAX[0] / w, MAX[1] / h);
	[w, h] = [w * fit, h * fit];
	// Video needs even sizes; HiDPI ones always are.
	const whole = (n: number) => (hidpi ? Math.round(n) : Math.round(n / 2) * 2);
	const clamp = (n: number, i: number) =>
		Math.min(MAX[i], Math.max(MIN[i], whole(n)));
	return { w: clamp(w, 0), h: clamp(h, 1), hidpi };
}

export type Virtual = ReturnType<typeof createVirtual>;

/** `ended`: the host refused, so the viewer is back to an ordinary display. */
export function createVirtual(app: App, ended: () => void) {
	const notice = el('display-notice');
	let wanted = false;
	let connected = false;
	/** The virtual display's ID, once it has been on. */
	let id: number | undefined;
	/** The display to go back to. */
	let before: number | undefined;
	let info: Hello['displays'];
	let last = '';
	let tries = 0;
	let timer: ReturnType<typeof setTimeout> | undefined;
	let answer: ReturnType<typeof setTimeout> | undefined;
	let noticeTimer: ReturnType<typeof setTimeout> | undefined;

	function send() {
		if (!wanted || !connected) return;
		if (!window.innerWidth || !window.innerHeight) return;
		const { w, h, hidpi } = matching(
			window.innerWidth,
			window.innerHeight,
			window.devicePixelRatio || 1
		);
		const command = cmd.virtualDisplay(w, h, hidpi);
		if (command === last) return;
		last = command;
		app.send(command);
		if (api.on) return;
		clearTimeout(answer);
		answer = setTimeout(
			() => failed("The Mac didn't make a matching display"),
			ANSWER_MS
		);
	}
	/** Ask again even if nothing changed here; the host ignores what it already has. */
	function claim() {
		last = '';
		send();
	}
	function later() {
		clearTimeout(timer);
		timer = setTimeout(send, DEBOUNCE_MS);
	}
	function forget() {
		wanted = false;
		id = before = undefined;
		tries = 0;
		clearTimeout(timer);
		clearTimeout(answer);
	}
	function say(text: string) {
		notice.textContent = text;
		notice.hidden = !text;
		clearTimeout(noticeTimer);
		if (text) noticeTimer = setTimeout(() => say(''), ERROR_MS);
	}
	function failed(error: string) {
		// A resize that failed leaves the display as it was, still this viewer's.
		if (!api.on) forget();
		clearTimeout(answer);
		say(error.slice(0, 200));
		ended();
	}

	window.addEventListener('resize', later);
	// Moved to a sharper or coarser monitor, which may leave the size in CSS pixels as it was.
	(function watch() {
		matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`).addEventListener(
			'change',
			() => {
				later();
				watch();
			},
			{ once: true }
		);
	})();
	// With several viewers matching, the one in use sets the size (as in resize.ts).
	window.addEventListener('focus', claim);
	document.addEventListener('visibilitychange', () => {
		if (!document.hidden) claim();
	});

	const api = {
		/** The host can make one, and this viewer may ask. */
		get offered() {
			return !!info?.virtual && app.remoteMac && !app.readOnly;
		},
		/** Asked for: the ordinary display must keep its size. */
		get wanted() {
			return wanted;
		},
		/** This viewer matches the display that is streamed. */
		get on() {
			return wanted && !!info?.virtual?.on && info.selected === id;
		},
		start() {
			if (!info?.virtual?.on) before = info?.selected;
			wanted = true;
			say('');
			claim();
		},
		/** Show display `to` instead. */
		leave(to: number) {
			// Going back removes the extra display at once. The host allows one switch at a
			// time, so on the way to another display it is left to go once nobody wants it.
			app.send(to === before ? cmd.leaveVirtual : cmd.display(to));
			forget();
		},
		hello(m: Hello) {
			info = m.displays;
			const first = !connected;
			connected = true;
			if (!wanted) return;
			// Another viewer chose a different display: don't take it back from them.
			const switched =
				id !== undefined &&
				info?.selected !== id &&
				info?.available.some((d) => d.id === id);
			if (!api.offered || switched) return forget();
			if (info?.virtual?.on && info.selected !== before) {
				id = info.selected;
				tries = 0;
				clearTimeout(answer);
			} else if (first && ++tries > TRIES)
				return failed("The Mac couldn't keep the matching display");
			// The host knows this viewer by its connection. Only a new one asks again: every
			// size brings all viewers a hello, and two would take turns forever.
			if (first) claim();
		},
		disconnected() {
			connected = false;
			clearTimeout(answer);
		},
		failed,
	};
	return api;
}
