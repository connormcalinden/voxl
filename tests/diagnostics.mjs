// "Copy for AI" in the real page, against a host made up here: what the report holds, that
// nothing private is in it, a host without /diagnostics and a refused clipboard. The page's
// clipboard is replaced, so this computer's own is never touched.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { chromium } from 'playwright-core';

const root = mkdtempSync(join(tmpdir(), 'voxl-diagnostics-'));
const esbuild = (...args) =>
	execFileSync(process.env.ESBUILD || 'esbuild', args, { encoding: 'utf8' });

// The rules, by the cases src/redact.rs is tested with.
const { redact } = await import(
	'data:text/javascript,' +
		encodeURIComponent(esbuild('web/src/redact.ts', '--format=esm'))
);
const cases = JSON.parse(readFileSync('tests/fixtures/redact.json', 'utf8'));
for (const { in: line, out, names } of cases) {
	assert.equal(redact(line, names), out);
	assert.equal(redact(out, names), out, 'again changes nothing');
}
console.log(`${cases.length} lines redacted as on the host`);

const TOKEN = 'correct-horse-7';
// *.localhost always means this computer, and counts as a secure page.
const HOST = 'studio-of-alice.localhost';
const DELAY = {
	host: { p50: 4.1, p95: 6.2 },
	network: { p50: 1.3, p95: 2.4 },
	decode: { p50: 3.5, p95: 5.6 },
	display: { p50: 0.7, p95: 0.8 },
	total: { p50: 9.6, p95: 14.9 },
};
/** Whether this host has GET /diagnostics. */
let modern = true;
/** What each request for it was given as its token. */
const asked = [];
const sockets = new Set();

const files = new Map();
const types = { js: 'text/javascript', html: 'text/html' };
function text(socket, message) {
	const body = Buffer.from(JSON.stringify(message));
	const head =
		body.length < 126
			? [0x81, body.length]
			: [0x81, 126, body.length >> 8, body.length & 255];
	socket.write(Buffer.concat([Buffer.from(head), body]));
}
const server = createServer((req, res) => {
	const url = new URL(req.url, 'http://host');
	const path = url.pathname === '/' ? '/index.html' : url.pathname;
	if (path === '/diagnostics' && modern) {
		asked.push(url.searchParams.get('token'));
		res.setHeader('content-type', 'application/json');
		res.end(
			JSON.stringify({
				version: '0.4.1',
				os: 'linux',
				encoder: 'NVENC (hardware)',
				size: { w: 640, h: 480 },
				flags: { framerate: '120', title: '(set, value hidden)' },
				stats: { encoded: 321 },
				log: [
					'[16:06:33 WARN voxl::video] stripe 0: NVENC kept failing; reopened it',
					// The host can't know every name it is reached by.
					`[16:06:34 INFO voxl] page http://${HOST}:${req.socket.localPort}/`,
				],
			})
		);
		return;
	}
	const file = files.get(path);
	res.statusCode = file ? 200 : 404;
	res.setHeader('content-type', types[path.split('.').pop()] ?? 'text/plain');
	res.end(file);
});
server.on('upgrade', (req, socket) => {
	const accept = createHash('sha1')
		.update(
			req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
		)
		.digest('base64');
	socket.write(
		'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n' +
			`Connection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`
	);
	sockets.add(socket);
	const ping = setInterval(
		() =>
			text(socket, { t: 'ping', s: 1, rtt: 2, encoder: 'NVENC (hardware)' }),
		500
	);
	socket.on('close', () => {
		clearInterval(ping);
		sockets.delete(socket);
	});
	socket.on('error', () => {});
	socket.resume();
	text(socket, { t: 'hello', w: 640, h: 480, audio: false, clipChunks: true });
});

/** As if the worker had sent it. */
const worker = (page, data) =>
	page.evaluate(
		(m) =>
			window.viewerWorker.dispatchEvent(
				new MessageEvent('message', { data: m })
			),
		data
	);
const has = (report, parts) => {
	for (const part of parts)
		assert.ok(report.includes(part), `no "${part}" in:\n${report}`);
};

/** Clicks the button right after such figures arrived. */
const copy = async (page, change = {}) => {
	await page.evaluate((c) => {
		window.viewerWorker.dispatchEvent(
			new MessageEvent('message', { data: { ...window.voxlStats, ...c } })
		);
		document.querySelector('#copy-report').click();
	}, change);
	await page.waitForFunction(() =>
		/^C(opied|ouldn't)/.test(
			document.querySelector('#report-state').textContent
		)
	);
	return page.evaluate(() => window.copies.at(-1));
};

let browser;
try {
	esbuild(
		'client=web/src/client/main.ts',
		'worker=web/src/worker.ts',
		'audio=web/src/worklets/audio.ts',
		'mic=web/src/worklets/mic.ts',
		'--bundle',
		'--format=iife',
		'--target=es2022',
		'--log-level=warning',
		'--outdir=' + root
	);
	for (const name of ['client.js', 'worker.js', 'audio.js', 'mic.js'])
		files.set('/' + name, readFileSync(join(root, name)));
	files.set(
		'/index.html',
		readFileSync('web/index.html', 'utf8')
			.replaceAll('{{viewer}}', 'test-build')
			.replaceAll('{{title}}', 'Voxl')
	);
	server.listen(0, '127.0.0.1');
	await once(server, 'listening');
	const { port } = server.address();

	browser = await chromium.launch({
		executablePath: process.env.BROWSER_BIN,
		args: ['--disable-background-networking'],
	});
	const errors = [];
	/** The viewer with its settings open. */
	const open = async () => {
		const page = await browser.newPage({
			viewport: { width: 1200, height: 900 },
		});
		page.setDefaultTimeout(10_000);
		page.on('pageerror', (e) => errors.push(e.message));
		await page.addInitScript(() => {
			window.copies = [];
			window.refuse = false;
			Object.defineProperty(navigator, 'clipboard', {
				value: {
					write: async ([item]) => {
						if (window.refuse) throw new DOMException('no', 'NotAllowedError');
						const blob = await item.getType('text/plain');
						window.copies.push(await blob.text());
					},
					writeText: async (s) => {
						if (window.refuse) throw new DOMException('no', 'NotAllowedError');
						window.copies.push(s);
					},
					readText: async () => '',
					read: async () => [],
				},
			});
			window.Worker = class extends Worker {
				constructor(...args) {
					super(...args);
					window.viewerWorker = this;
				}
			};
		});
		await page.goto(`http://${HOST}:${port}/?token=${TOKEN}&stats=1`);
		await page.waitForFunction(() => window.voxlStats?.rtt === 2);
		await page.mouse.move(1180, 12);
		await page.click('#settings-btn');
		return page;
	};
	// Whatever a browser or a library may put into an error.
	const PLANTED = [
		'hunter2',
		'192.168.178.20',
		'2001:db8::77',
		'ac:de:48:00:11:22',
		'desk.example.org',
		'bob',
		'0f1e2d3c4b5a69788796a5b4c3d2e1f0',
	];
	const plant = async (page) => {
		await worker(page, {
			t: 'log',
			s:
				'stripe 0 decoder error: wss://bob:hunter2@desk.example.org:8443/ws?token=hunter2 ' +
				'from 192.168.178.20:6901, [2001:db8::77]:443 and ac:de:48:00:11:22',
		});
		await worker(page, {
			t: 'log',
			s: 'configure failed at /home/bob/x.js:1:2 password=hunter2 0f1e2d3c4b5a69788796a5b4c3d2e1f0',
		});
		await page.evaluate(
			(t) =>
				window.dispatchEvent(
					new ErrorEvent('error', {
						message: `failed: ${location.href} token ${t}`,
					})
				),
			TOKEN
		);
	};
	const clean = (report) => {
		for (const secret of [...PLANTED, TOKEN, HOST, 'studio-of-alice'])
			assert.ok(!report.includes(secret), `"${secret}" in:\n${report}`);
	};

	{
		const page = await open();
		await plant(page);
		// Read at once: the worker's own figures, without frames, follow twice a second.
		assert.deepEqual(
			await page.evaluate((delay) => {
				window.viewerWorker.dispatchEvent(
					new MessageEvent('message', {
						data: { ...window.voxlStats, delay },
					})
				);
				return Object.keys(delay).map((part) =>
					[...document.querySelectorAll(`#delay-${part} td`)].map(
						(cell) => cell.textContent
					)
				);
			}, DELAY),
			Object.values(DELAY).map(({ p50, p95 }) => [
				p50.toFixed(1) + ' ms',
				p95.toFixed(1) + ' ms',
			])
		);
		assert.match(await page.textContent('#delay-network th'), /estimated/i);
		const report = await copy(page, { delay: DELAY, codec: 'avc1.640034' });
		has(report, [
			// The viewer: browser, system and GPU.
			'## Viewer',
			'test-build',
			'Chrome/',
			'- OS: ',
			'- GPU: ',
			'## Connection',
			'Round trip: 2 ms',
			'640 × 480',
			'NVENC (hardware)',
			'## Delay',
			'| Host | 4.1 ms | 6.2 ms |',
			'| Network (estimated) | 1.3 ms | 2.4 ms |',
			'| Total | 9.6 ms | 14.9 ms |',
			'## Decoder',
			'avc1.640034',
			'## Viewer events and errors',
			'stripe 0 decoder error',
			':8443/ws',
			'configure failed',
			'page error: failed',
			'## Host',
			'"version": "0.4.1"',
			'"framerate": "120"',
			'NVENC kept failing',
		]);
		clean(report);
		assert.deepEqual(asked, [TOKEN], 'the host gets the login');
		assert.equal(await page.isVisible('#report-text'), false);
		assert.equal(await page.textContent('#report-state'), 'Copied');
		console.log('Delay rows, a complete report and planted secrets passed');

		// A refused clipboard shows the same text, selected.
		await page.evaluate(() => (window.refuse = true));
		await copy(page, { delay: DELAY });
		await page.waitForSelector('#report-text', { state: 'visible' });
		const box = await page.$eval('#report-text', (e) => ({
			text: e.value,
			selected: e.value.slice(e.selectionStart, e.selectionEnd),
			focused: document.activeElement === e,
		}));
		has(box.text, ['## Viewer', '## Delay', '## Host', 'NVENC kept failing']);
		clean(box.text);
		assert.equal(box.selected, box.text);
		assert.ok(box.focused);
		assert.equal(await page.evaluate(() => window.copies.length), 1);
		await page.evaluate(() => (window.refuse = false));
		await copy(page);
		assert.equal(await page.isVisible('#report-text'), false);
		console.log('A refused clipboard passed');

		// The connection goes and comes back: the report says so.
		for (const socket of sockets) socket.destroy();
		await page.waitForFunction(() =>
			document.querySelector('#connection').textContent.includes('Reconnect')
		);
		await page.waitForFunction(
			() => document.querySelector('#connection').textContent === 'Connected'
		);
		has(await copy(page), ['1 disconnects', ' disconnected\n']);
		console.log('A lost connection in the report passed');
		await page.close();
	}
	{
		modern = false;
		const page = await open();
		await plant(page);
		// Such a host's viewer may be newer, but it still has its own half to tell.
		const report = await copy(page);
		has(report, [
			'## Viewer',
			'Round trip: 2 ms',
			'## Delay',
			'stripe 0 decoder error',
			'## Host',
			'has no diagnostics',
		]);
		clean(report);
		assert.match(await page.textContent('#report-state'), /without the host/);
		await page.close();
		console.log('A host without /diagnostics passed');
	}
	assert.deepEqual(errors, []);
} finally {
	await browser?.close();
	for (const socket of sockets) socket.destroy();
	server.close();
	rmSync(root, { recursive: true, force: true });
}
