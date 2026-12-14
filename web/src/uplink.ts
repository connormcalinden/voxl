// Keep speech off the ordered camera/clipboard stream. The desktop connection
// owns the grant. Proxies and older hosts can still use in-band audio.
import { Bin } from './protocol';
import type { FromWorker } from './protocol';

export function uplink(post: (m: FromWorker) => void) {
	let voice: WebSocket | null = null;
	let sharing = false;
	let ready = false;
	let lastAck = 0;
	let rtt: number | null = null;
	let skipped = 0;
	let late = 0;
	let quality = 1;
	let changed = -Infinity;
	let blocked = false;
	let dropped = 0;
	let minRtt = Infinity;
	function close() {
		const old = voice;
		voice = null;
		ready = false;
		rtt = null;
		old?.close();
	}
	function mic(on: boolean) {
		close();
		sharing = on;
		skipped = late = 0;
		minRtt = Infinity;
	}
	function attach(url: string, key: string) {
		if (!sharing) return;
		close();
		const dest = new URL(url);
		dest.pathname = dest.pathname.replace(/\/ws$/, '/voice');
		if (dest.href === url) return;
		let socket: WebSocket;
		try {
			socket = new WebSocket(dest.href);
		} catch {
			return;
		}
		voice = socket;
		socket.addEventListener('open', () => {
			if (voice === socket) socket.send(key);
		});
		socket.addEventListener('close', () => {
			if (voice === socket) close();
		});
		socket.addEventListener('message', ({ data }) => {
			if (voice !== socket) return;
			lastAck = performance.now();
			if (data === 'ready') {
				ready = true;
				return;
			}
			const [sent, count] = String(data).split(',').map(Number);
			rtt = (Math.floor(lastAck) - sent) >>> 0;
			minRtt = Math.min(minRtt, rtt);
			if (count > late || rtt > minRtt + 100) adapt(true);
			late = count;
		});
	}
	function adapt(busy: boolean) {
		const now = performance.now();
		if (now - changed < (busy ? 700 : 5000)) return;
		const q = busy
			? Math.max(0.15, quality * 0.65)
			: Math.min(1, quality + 0.1);
		if (q === quality) return;
		changed = now;
		quality = q;
		post({ t: 'cameraRate', factor: q });
	}
	function media(ws: WebSocket, data: ArrayBuffer, at?: number) {
		const [type, key] = new Uint8Array(data, 0, Math.min(data.byteLength, 2));
		const age =
			at == null ? 0 : performance.timeOrigin + performance.now() - at;
		if (type === Bin.Camera) {
			const busy = ws.bufferedAmount > 48 * 1024 || age > 180;
			if (busy || (blocked && !key)) {
				dropped++;
				if (busy) adapt(true);
				if (!busy || !blocked) post({ t: 'camkf' });
				blocked = true;
				return true;
			}
			blocked = false;
			if (ws.bufferedAmount < 4096 && (rtt === null || rtt < minRtt + 50))
				adapt(false);
			return false;
		}
		if (type !== Bin.MicOpus && type !== Bin.MicPcm) return false;
		if (!sharing) return true;
		const now = performance.now();
		if (ready && now - lastAck > 1500) close();
		const dedicated =
			ready && voice?.readyState === WebSocket.OPEN ? voice : null;
		if (
			age > 120 ||
			(dedicated
				? dedicated.bufferedAmount > data.byteLength * 3
				: ws.bufferedAmount > 8192)
		) {
			skipped++;
			adapt(true);
			return true;
		}
		if (!dedicated) return false;
		const frame = new Uint8Array(data.byteLength + 4);
		new DataView(frame.buffer).setUint32(0, Math.floor(now));
		frame.set(new Uint8Array(data), 4);
		dedicated.send(frame);
		return true;
	}
	return {
		mic,
		attach,
		media,
		reset() {
			mic(false);
			quality = 1;
			changed = -Infinity;
			blocked = false;
			dropped = 0;
		},
		stats: () => ({
			voiceReady: ready,
			voiceRtt: rtt,
			voiceDropped: skipped + late,
			cameraRate: quality,
			cameraDropped: dropped,
		}),
	};
}
