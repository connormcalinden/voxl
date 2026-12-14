// Isolated world. A port exists only while Meet has a live Voxl track.
(() => {
	const origin = location.origin;
	function channel(name, requestKey, frameKey) {
		let port;
		let retry;
		let delay = 500;
		const send = (frame, at = Date.now()) =>
			window.postMessage({ [frameKey]: frame, voxlReceived: at }, origin);

		function connect() {
			if (!chrome.runtime?.id || port) return;
			port = chrome.runtime.connect({ name });
			port.onMessage.addListener((frame) => {
				delay = 500;
				send(frame.data, frame.at);
			});
			port.onDisconnect.addListener(() => {
				void chrome.runtime.lastError;
				port = undefined;
				send('reset');
				retry = setTimeout(connect, delay);
				delay = Math.min(5000, delay * 2);
			});
		}

		function stop() {
			clearTimeout(retry);
			port?.disconnect();
			port = undefined;
		}

		window.addEventListener('message', (event) => {
			if (event.source !== window || event.origin !== location.origin) return;
			switch (event.data?.[requestKey]) {
				case 'start':
					clearTimeout(retry);
					connect();
					break;
				case 'stop':
					stop();
					break;
				case 'kf':
					port?.postMessage('kf');
					break;
			}
		});
		window.addEventListener('pagehide', stop);
	}
	channel('voxl-camera', 'voxlCameraRequest', 'voxlCameraFrame');
	channel('voxl-microphone', 'voxlMicRequest', 'voxlMicFrame');
})();
