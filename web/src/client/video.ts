// Presenting decoded frames and fitting the desktop to the window.
import type { Stripe } from '../protocol';
import type { App } from './app';

const gcd = (a: number, b: number): number => (b ? gcd(b, a % b) : a);

/**
 * Prefer handing decoded frames to a <video> via MediaStreamTrackGenerator: the
 * compositor scans YUV out directly instead of rasterizing into a 2D canvas. One
 * <video> per encoded stripe, stacked; the worker writes every stripe of a frame to its
 * track itself, so nothing this thread does holds a frame up.
 */
export function createVideo(
	app: App,
	canvas: HTMLCanvasElement,
	useVideo: boolean,
	onLayout: () => void
) {
	let videos: HTMLVideoElement[] = [];
	let stripes: Stripe[] = [[0, 1]];
	let hellos = 0;
	if (useVideo) canvas.style.display = 'none';

	function clear() {
		for (const v of videos) v.remove();
		videos = [];
	}

	function build(list: Stripe[]) {
		stripes = list;
		hellos++;
		clear();
		if (!useVideo) return;
		const tracks: WritableStream<VideoFrame>[] = [];
		for (const [y, h] of list) {
			const gen = new MediaStreamTrackGenerator({ kind: 'video' });
			const video = document.createElement('video');
			video.className = 'stripe';
			video.muted = true;
			video.autoplay = true;
			video.playsInline = true;
			video.disablePictureInPicture = true;
			video.style.top = `${(y / app.desk.h) * 100}%`;
			video.style.height = `${(h / app.desk.h) * 100}%`;
			video.srcObject = new MediaStream([gen]);
			app.surface.appendChild(video);
			video.play().catch(() => {});
			videos.push(video);
			tracks.push(gen.writable);
		}
		try {
			app.post({ t: 'tracks', hello: hellos, tracks }, tracks);
		} catch {
			app.post({ t: 'tracks', hello: hellos, tracks: [] });
		}
	}

	/** The worker can't write to the tracks and draws on the canvas. */
	function showCanvas() {
		useVideo = false;
		clear();
		canvas.style.display = '';
	}

	function layout() {
		const { w: dw, h: dh } = app.desk;
		if (!dw) return;
		const vw = window.innerWidth,
			vh = window.innerHeight;
		const dpr = window.devicePixelRatio || 1;
		// Snap the height so every stripe boundary lands on a whole device pixel;
		// otherwise the stacked stripe layers show hairline seams.
		const q = dh / stripes.reduce((g, [y]) => gcd(g, y), dh);
		const devH = Math.max(
			q,
			Math.floor(((Math.min(vw / dw, vh / dh) || 1) * dh * dpr) / q) * q
		);
		app.view.scale = devH / dpr / dh;
		app.surface.style.width = `${dw * app.view.scale}px`;
		app.surface.style.height = `${dh * app.view.scale}px`;
		onLayout();
	}

	return { build, layout, showCanvas };
}
