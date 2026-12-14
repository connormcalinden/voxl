// Main world, before Meet caches the media APIs. Only a request selecting
// Voxl Camera gets a synthetic track. Leave other cameras and audio alone.
(() => {
	const devices = navigator.mediaDevices;
	if (
		!devices ||
		!window.VideoDecoder ||
		!HTMLCanvasElement.prototype.captureStream
	)
		return;

	const deviceId = 'voxl-camera-v1';
	const groupId = 'voxl-video';
	const label = 'Voxl Camera';
	const width = 1280;
	const height = 720;
	const frameRate = 30;
	const settings = {
		deviceId,
		groupId,
		width,
		height,
		frameRate,
		aspectRatio: width / height,
	};
	const info = { deviceId, groupId, label, kind: 'videoinput' };
	const capabilities = () => ({
		deviceId,
		groupId,
		width: { min: width, max: width },
		height: { min: height, max: height },
		frameRate: { min: 1, max: frameRate },
		aspectRatio: { min: width / height, max: width / height },
	});
	const enumerate = devices.enumerateDevices.bind(devices);
	const capture = devices.getUserMedia.bind(devices);
	const tracks = new Set();
	const canvas = document.createElement('canvas');
	canvas.width = width;
	canvas.height = height;
	const context = canvas.getContext('2d', { alpha: false });
	let decoder;
	let next;
	let idle;
	let lastRequest = -Infinity;

	function request(action) {
		window.postMessage({ voxlCameraRequest: action }, location.origin);
	}

	function reset() {
		if (decoder && decoder.state !== 'closed') decoder.close();
		decoder = undefined;
		next = undefined;
		clearTimeout(idle);
		context.fillStyle = 'black';
		context.fillRect(0, 0, width, height);
		for (const track of tracks) track.requestFrame?.();
	}

	function recover() {
		reset();
		if (performance.now() - lastRequest > 500) {
			lastRequest = performance.now();
			request('kf');
		}
	}

	function receive(encoded) {
		if (encoded === 'reset') return reset();
		if (encoded.length > 1400000) return;
		const msg = Uint8Array.from(atob(encoded), (c) => c.charCodeAt(0));
		if (msg.length <= 6 || msg[0] !== 0x14 || msg[1] > 1) return;
		const key = msg[1] === 1;
		const seq = new DataView(msg.buffer).getUint32(2);
		if ((!key && seq !== next) || decoder?.decodeQueueSize > 4)
			return recover();
		if (!decoder) {
			decoder = new VideoDecoder({
				output(frame) {
					try {
						context.drawImage(frame, 0, 0, width, height);
						clearTimeout(idle);
						idle = setTimeout(recover, 2500);
					} finally {
						frame.close();
					}
				},
				error: recover,
			});
			decoder.configure({ codec: 'avc1.42E01F', optimizeForLatency: true });
		}
		decoder.decode(
			new EncodedVideoChunk({
				type: key ? 'key' : 'delta',
				timestamp: Math.round(performance.now() * 1000),
				data: msg.subarray(6),
			})
		);
		next = (seq + 1) >>> 0;
	}

	window.addEventListener('message', (event) => {
		if (
			event.source !== window ||
			event.origin !== location.origin ||
			!tracks.size
		)
			return;
		const frame = event.data?.voxlCameraFrame;
		if (typeof frame !== 'string') return;
		try {
			receive(frame);
		} catch {
			recover();
		}
	});

	function register(track) {
		const stop = track.stop.bind(track);
		const clone = track.clone.bind(track);
		const release = () => {
			if (tracks.delete(track) && !tracks.size) {
				reset();
				request('stop');
			}
		};
		Object.defineProperty(track, 'label', { value: label });
		track.getSettings = () => ({ ...settings });
		track.getCapabilities = capabilities;
		track.clone = () => register(clone());
		track.stop = () => {
			stop();
			release();
		};
		track.addEventListener('ended', release, { once: true });
		if (track.readyState === 'live') {
			tracks.add(track);
			if (tracks.size === 1) {
				reset();
				request('start');
			}
		}
		return track;
	}

	window.addEventListener('pagehide', () => {
		for (const track of tracks) track.stop();
	});

	devices.enumerateDevices = async () => [
		...(await enumerate()),
		{ ...info, toJSON: () => ({ ...info }), getCapabilities: capabilities },
	];

	devices.getUserMedia = async (constraints) => {
		const id = constraints?.video?.deviceId;
		const selected = id?.exact ?? id?.ideal ?? id;
		if (
			!(Array.isArray(selected)
				? selected.includes(deviceId)
				: selected === deviceId)
		)
			return capture(constraints);
		const stream = constraints.audio
			? await capture({ audio: constraints.audio })
			: new MediaStream();
		try {
			stream.addTrack(
				register(canvas.captureStream(frameRate).getVideoTracks()[0])
			);
			return stream;
		} catch (err) {
			stream.getTracks().forEach((t) => t.stop());
			throw err;
		}
	};
})();
