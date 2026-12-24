// Runs in the viewer's worker: reads the clock that bench/loadgen.c draws into every
// frame, off each decoded frame at the moment the worker has drawn it.
{
	const out = new BroadcastChannel('bench');
	const small = new OffscreenCanvas(20, 2);
	const read = small.getContext('2d', { willReadFrequently: true });
	const { prototype } = OffscreenCanvasRenderingContext2D;
	const { drawImage } = prototype;
	let shown = [];
	prototype.drawImage = function (image, ...at) {
		drawImage.call(this, image, ...at);
		if (!(image instanceof VideoFrame)) return;
		const now = Date.now();
		// 20 x 2 blocks of 24 px: 24 bits of milliseconds, then 16 of frame number.
		read.imageSmoothingEnabled = false;
		drawImage.call(read, image, 0, 0, 480, 48, 0, 0, 20, 2);
		const px = read.getImageData(0, 0, 20, 2).data;
		let ms = 0;
		let id = 0;
		for (let b = 0; b < 40; b++) {
			if (px[b * 4 + 1] < 128) continue;
			if (b < 24) ms += 2 ** b;
			else id += 2 ** (b - 24);
		}
		shown.push([now, (now - ms) & 0xffffff, id]);
	};
	const { postMessage } = self;
	self.postMessage = function (m, ...rest) {
		if (m?.t === 'stats' || m?.t === 'log' || m?.t === 'status')
			out.postMessage(m);
		return postMessage.call(self, m, ...rest);
	};
	setInterval(() => out.postMessage({ t: 'shown', shown: shown.splice(0) }), 100);
}
