// Only the extension worker sees the pairing key. The page can request a
// camera, microphone or keyframe, never a URL, a credential or a desktop command.
async function proof(client, response) {
	if (!/^[a-f0-9]{32}:[A-Za-z0-9+/]{43}=$/.test(response))
		throw new Error('Bad camera challenge');
	const [server, tag] = response.split(':');
	const challenge = client + ':' + server;
	const secret = await (
		await fetch(chrome.runtime.getURL('pairing.json'))
	).json();
	const utf8 = new TextEncoder();
	const key = await crypto.subtle.importKey(
		'raw',
		utf8.encode(secret),
		{ name: 'HMAC', hash: 'SHA-256' },
		false,
		['sign', 'verify']
	);
	const signatureBytes = Uint8Array.from(atob(tag), (c) => c.charCodeAt(0));
	if (
		!(await crypto.subtle.verify(
			'HMAC',
			key,
			signatureBytes,
			utf8.encode('server:' + challenge)
		))
	)
		throw new Error('Unpaired camera relay');
	const signature = await crypto.subtle.sign(
		'HMAC',
		key,
		utf8.encode('client:' + challenge)
	);
	return btoa(String.fromCharCode(...new Uint8Array(signature)));
}

chrome.runtime.onConnect.addListener((port) => {
	if (
		(port.name !== 'voxl-camera' && port.name !== 'voxl-microphone') ||
		port.sender?.frameId !== 0 ||
		port.sender?.origin !== 'https://meet.google.com'
	) {
		port.disconnect();
		return;
	}
	const mic = port.name === 'voxl-microphone';
	const socket = new WebSocket(
		mic ? 'ws://127.0.0.1:16902/microphone' : 'ws://127.0.0.1:16902/camera'
	);
	// Keep the MV3 worker alive even while the viewer has its camera off.
	const ping = setInterval(() => {
		if (socket.readyState === WebSocket.OPEN) socket.send('ping');
	}, 15000);
	const nonce = crypto.randomUUID().replaceAll('-', '');
	const deadline = setTimeout(() => socket.close(), 6000);
	socket.addEventListener('open', () => socket.send(nonce));
	let paired = false;
	port.onDisconnect.addListener(() => socket.close());
	socket.addEventListener('close', () => {
		clearInterval(ping);
		clearTimeout(deadline);
		port.disconnect();
	});
	port.onMessage.addListener((msg) => {
		if (!mic && paired && msg === 'kf' && socket.readyState === WebSocket.OPEN)
			socket.send('kf');
	});
	socket.addEventListener('message', async ({ data }) => {
		try {
			if (!paired) {
				socket.send(await proof(nonce, data));
				clearTimeout(deadline);
				paired = true;
			} else if (data !== 'pong') {
				// Both ends run on this Mac. Bound time spent waiting in the
				// extension port and the Meet page's task queue.
				port.postMessage({ data, at: Date.now() });
			}
		} catch {
			socket.close();
		}
	});
});
