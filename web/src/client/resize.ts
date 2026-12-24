// Dynamic resolution: ask the server for a desktop that matches this window, so it
// is shown 1:1 instead of being scaled down. Sent on connect, debounced when the
// window changes size (sidebar drags, fullscreen, rotating a tablet), and when the
// window gets focus or is shown again: with several viewers open, the one in use
// sets the size and the others show the desktop scaled.
import { cmd } from '../protocol';
import type { App } from './app';
import { el } from './app';
import { preference, remember } from './device';

const DEBOUNCE_MS = 250;

/** `paused`: the desktop is a display made for a viewer's window (virtual.ts). */
export function createResize(app: App, paused: () => boolean) {
	let scale = 0;
	let last = '';
	let timer: ReturnType<typeof setTimeout> | undefined;
	// ?scale= overrides the server's desktop-pixels-per-CSS-pixel (e.g. 2 for sharper text).
	const override = Number(new URLSearchParams(location.search).get('scale'));
	const select = el<HTMLSelectElement>('scale');
	select.value = preference('scale');
	if (!select.value) select.value = '';
	select.addEventListener('change', () => {
		remember('scale', select.value);
		send();
	});

	function send() {
		if (paused() || !scale || !window.innerWidth || !window.innerHeight) return;
		const s = override > 0 ? override : Number(select.value) || scale;
		const w = Math.round(window.innerWidth * s);
		const h = Math.round(window.innerHeight * s);
		const key = `${w},${h}`;
		if (key === last) return;
		last = key;
		app.send(cmd.resize(w, h));
	}

	/** From each hello: whether the server resizes (and at what scale). */
	function setup(cfg: { scale: number } | undefined) {
		const s = cfg?.scale ?? 0;
		// Each resize restarts the stream with a new hello to every viewer. Asking again
		// on each would make two windows of different sizes take turns forever, so only
		// a new connection (a disconnect clears the scale) or a new scale asks again;
		// otherwise claim() does.
		if (s !== scale) last = '';
		scale = s;
		el('scale-row').hidden = !scale || override > 0;
		send();
	}

	/** Ask for this window's size again, even if it was asked for before. */
	function claim() {
		last = '';
		send();
	}

	window.addEventListener('focus', claim);
	document.addEventListener('visibilitychange', () => {
		if (!document.hidden) claim();
	});

	window.addEventListener('resize', () => {
		clearTimeout(timer);
		timer = setTimeout(send, DEBOUNCE_MS);
	});
	return { setup, send };
}
