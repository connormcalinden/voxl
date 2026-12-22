// Exact pixels of settled text (src/exact.rs), on a canvas over the video. The host names
// the blocks that change ahead of the frame that changes them; until that is decoded, the
// video underneath shows them as they were.

export function exactLayer() {
	let ctx: OffscreenCanvasRenderingContext2D | null = null;
	let cols = 0;
	/** Messages so far, and the one that last cleared each block. */
	let count = 0;
	let cleared = new Float64Array(0);

	/** Everything if there are no runs. */
	function clear(b?: Uint8Array) {
		count++;
		if (!ctx || !cols) return;
		if (!b || b.length < 8) {
			cleared.fill(count);
			ctx.clearRect(0, 0, ctx.canvas.width, ctx.canvas.height);
			return;
		}
		const v = new DataView(b.buffer, b.byteOffset, b.length);
		for (let i = 2; i + 6 <= b.length; i += 6) {
			let at = v.getUint32(i);
			const end = Math.min(at + v.getUint16(i + 4), cleared.length);
			cleared.fill(count, at, end);
			while (at < end) {
				const x = at % cols;
				const n = Math.min(end - at, cols - x);
				ctx.clearRect(x * 16, ((at - x) / cols) * 16, n * 16, 16);
				at += n;
			}
		}
	}

	async function patch(b: Uint8Array<ArrayBuffer>) {
		const mine = ++count;
		if (!ctx || !cols) return;
		const v = new DataView(b.buffer, b.byteOffset, b.length);
		const [c0, r0, w, h] = [6, 8, 10, 12].map((i) => v.getUint16(i));
		const png = b.subarray(14 + Math.ceil((w * h) / 8));
		let image: ImageBitmap;
		try {
			image = await createImageBitmap(new Blob([png], { type: 'image/png' }));
		} catch {
			return; // The video still shows it.
		}
		// Whether to draw a block: one of the patch, and not cleared while it was decoded.
		const good = (r: number, c: number) => {
			const i = r * w + c;
			const at = (r0 + r) * cols + c0 + c;
			return (b[14 + (i >> 3)] >> (i & 7)) & 1 && cleared[at] < mine;
		};
		for (let r = 0; r < h; r++)
			for (let c = 0; c < w; c++) {
				const start = c;
				while (c < w && good(r, c)) c++;
				if (c === start) continue;
				const [x, y, n] = [start * 16, r * 16, (c - start) * 16];
				ctx.drawImage(image, x, y, n, 16, c0 * 16 + x, r0 * 16 + y, n, 16);
			}
		image.close();
	}

	return {
		attach(c: OffscreenCanvas | undefined) {
			try {
				ctx = c?.getContext('2d') ?? null;
			} catch {
				ctx = null;
			}
		},
		on: () => ctx !== null && typeof createImageBitmap === 'function',
		/** The desktop's size, at the start and whenever it changes. */
		reset(w: number, h: number) {
			if (!ctx) return;
			// Also wipes it.
			ctx.canvas.width = w;
			ctx.canvas.height = h;
			cols = Math.ceil(w / 16);
			// Patches still being decoded are of the old picture.
			cleared = new Float64Array(cols * Math.ceil(h / 16)).fill(++count);
		},
		clear,
		patch,
	};
}
