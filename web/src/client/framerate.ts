// The frame rate asked of the server: what this screen can show, or the viewer's own
// choice. More frames than the screen refreshes would cost the host, the network and this
// computer work nobody sees. The server sends no more than its --framerate, and with
// several viewers as many as the fastest one asks for.
import { cmd } from '../protocol';
import type { App } from './app';
import { el } from './app';
import { preference, remember } from './device';

const CHOICES = [30, 60, 90, 120, 144, 165, 240];
/** Refresh rates screens have; a measurement this close to one is that one. */
const COMMON = [
	30, 48, 50, 60, 72, 75, 90, 100, 120, 144, 160, 165, 170, 175, 180, 200, 240,
	280, 300, 360, 480, 500,
];
const SNAP = 0.02;
const FRAMES = 40;
/** The window may move to another screen without any event saying so. */
const RECHECK_MS = 10_000;
const CONFIRM_MS = 500;

/** The refresh rate behind the times between animation frames (ms), 0 if unclear. */
function refreshRate(gaps: number[]): number {
	// A busy page skips refreshes, which only makes gaps longer: go by the short ones.
	const sorted = [...gaps];
	sorted.sort((a, b) => a - b);
	const short = sorted[sorted.length >> 2];
	if (!(short > 1)) return 0;
	// Browsers may round the times to a millisecond, so average the ones like it.
	const alike = gaps.filter((g) => g > short * 0.7 && g < short * 1.3);
	const hz = (1000 * alike.length) / alike.reduce((a, b) => a + b, 0);
	const near = COMMON.reduce((a, b) =>
		Math.abs(b - hz) < Math.abs(a - hz) ? b : a
	);
	return Math.abs(near - hz) <= near * SNAP ? near : Math.ceil(hz);
}

export function createFrameRate(app: App) {
	const select = el<HTMLSelectElement>('frame-rate');
	/** The host's --framerate; 0 while disconnected or if it takes no requests. */
	let max = 0;
	/** This screen's refresh rate, 0 until known. */
	let screenRate = 0;
	/** A reading that wants confirming before the rate goes down to it. */
	let lower = 0;
	let measuring = false;
	let last = 0;

	function send() {
		const rate = Number(select.value) || screenRate;
		if (!max || !rate || rate === last) return;
		last = rate;
		app.send(cmd.frameRate(rate));
	}

	function label() {
		const auto = select.options[0];
		if (!auto) return;
		const text = screenRate
			? `Match this screen (${Math.min(screenRate, max)} fps)`
			: 'Match this screen';
		if (auto.text !== text) auto.text = text;
	}

	function fill() {
		const saved = Number(preference('frame-rate'));
		const rates = CHOICES.filter((r) => r < max);
		select.replaceChildren(
			new Option('', ''),
			...rates.map((r) => new Option(`${r} fps`, String(r))),
			new Option(`${max} fps (host limit)`, String(max))
		);
		// A choice made for a faster host stays saved, and means this one's limit.
		const closest = rates.find((r) => r >= saved) ?? max;
		select.value = saved ? String(closest) : '';
		label();
	}

	function reading(hz: number) {
		if (!hz || !max) return;
		// A page busy throughout reads low, and a stream slowed by mistake is worse than one
		// too fast for a moment: go down only when two readings agree.
		if (hz >= screenRate && screenRate) {
			screenRate = hz;
			lower = 0;
		} else if (lower) {
			screenRate = Math.max(hz, lower);
			lower = 0;
		} else {
			lower = hz;
			setTimeout(measure, CONFIRM_MS);
			return;
		}
		label();
		send();
	}

	function measure() {
		if (measuring || !max || document.hidden) return;
		measuring = true;
		const gaps: number[] = [];
		let before = 0;
		const tick = (now: number) => {
			if (before) gaps.push(now - before);
			before = now;
			if (gaps.length < FRAMES && max && !document.hidden) {
				requestAnimationFrame(tick);
				return;
			}
			measuring = false;
			if (gaps.length >= FRAMES) reading(refreshRate(gaps));
		};
		requestAnimationFrame(tick);
	}

	select.addEventListener('change', () => {
		remember('frame-rate', select.value);
		send();
	});
	document.addEventListener('visibilitychange', measure);
	// Where supported, fires when the window moves to another screen.
	(window.screen as Screen & Partial<EventTarget>).addEventListener?.(
		'change',
		measure
	);
	setInterval(measure, RECHECK_MS);

	/** From each hello: the host's limit, if it takes requests. */
	function setup(limit: number | undefined) {
		const next = limit ?? 0;
		if (!next) last = 0;
		if (next !== max) {
			max = next;
			if (max) fill();
		}
		el('frame-rate-row').hidden = !max;
		send();
		measure();
	}

	return { setup };
}
