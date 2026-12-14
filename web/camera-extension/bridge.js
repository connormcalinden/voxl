// Isolated world. A port exists only while Meet has a live Voxl track.
(() => {
	const origin = location.origin;
	let port;
	let retry;
	let delay = 500;
	const send = (frame) =>
		window.postMessage({ voxlCameraFrame: frame }, origin);

	function connect() {
		if (!chrome.runtime?.id || port) return;
		port = chrome.runtime.connect({ name: 'voxl-camera' });
		port.onMessage.addListener((frame) => {
			delay = 500;
			send(frame);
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
		switch (event.data?.voxlCameraRequest) {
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
})();
