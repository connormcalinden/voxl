// "Match this window" in the display picker (web/src/client/virtual.ts), in a real browser
// against a pretend Mac host: only its hellos and display switches, no video. Needs esbuild.
// BROWSER_BIN=/path/to/chrome ESBUILD=/path/to/esbuild node tests/virtual-display.mjs
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { chromium } from 'playwright-core';

const out = mkdtempSync(join(tmpdir(), 'voxl-vdisp-'));
/** Pictures of the menu, for a person to look at. */
const shots = process.env.SHOTS;
const REAL = [
	{ id: 1, name: 'Display 1 · Main' },
	{ id: 2, name: 'Display 2' },
];
const VIRTUAL = 77;

/** What the host is, and all the display commands it was sent. */
let host;
const sockets = new Set();
function reset(options = {}) {
	host = {
		selected: 1,
		before: 1,
		alive: false,
		size: [1600, 1000],
		sent: [],
		displays: REAL,
		offered: true,
		extra: {},
		answers: true,
		...options,
	};
}
function hello() {
	const displays = {
		selected: host.selected,
		available: [
			...host.displays,
			...(host.alive ? [{ id: VIRTUAL, name: 'Display 3' }] : []),
		],
	};
	if (host.offered) displays.virtual = { on: host.selected === VIRTUAL };
	const [w, h] = host.size;
	return { t: 'hello', os: 'macos', w, h, displays, ...host.extra };
}
function text(socket, message) {
	const d = Buffer.from(JSON.stringify(message));
	const head =
		d.length < 126 ? [0x81, d.length] : [0x81, 126, d.length >> 8, d.length];
	socket.write(Buffer.concat([Buffer.from(head), d]));
}
const tell = (message) => sockets.forEach((s) => text(s, message));
const drop = () => sockets.forEach((s) => s.destroy());
/** Like the real one: every display switch ends all connections. */
function show(id) {
	host.selected = id;
	tell({ t: 'close' });
}
function command(socket, line) {
	const [name, ...rest] = line.split(',');
	if (!['vd', 'ds', 'sz'].includes(name)) return;
	host.sent.push(line);
	if (name === 'ds') show(Number(rest[0]));
	if (name !== 'vd' || !host.answers) return;
	if (host.error) return tell({ t: 'vdisp', error: host.error });
	if (rest[0] === '0') {
		host.alive = false;
		return show(host.before);
	}
	const size = [rest[1], rest[2]].map((n) => n * (rest[3] === '1' ? 2 : 1));
	const same = String(size) === String(host.size);
	host.size = size;
	if (host.selected !== VIRTUAL) {
		host.before = host.selected;
		host.alive = true;
		show(VIRTUAL);
	} else if (!same) tell(hello());
}
const files = {
	'/': ['text/html', () => readFileSync('web/index.html')],
	'/inter.woff2': ['font/woff2', () => readFileSync('web/inter.woff2')],
	'/client.js': ['text/javascript', () => readFileSync(join(out, 'client.js'))],
	'/worker.js': ['text/javascript', () => readFileSync(join(out, 'worker.js'))],
};
const server = createServer((req, res) => {
	const file = files[new URL(req.url, 'http://x').pathname];
	if (!file) return res.writeHead(404).end();
	res.writeHead(200, { 'content-type': file[0] }).end(file[1]());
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
	socket.on('close', () => sockets.delete(socket));
	socket.on('error', () => {});
	let buf = Buffer.alloc(0);
	socket.on('data', (d) => {
		buf = Buffer.concat([buf, d]);
		// The viewer's commands are short: one frame each, masked.
		while (buf.length >= 6) {
			const n = buf[1] & 127;
			assert.ok(n < 126, 'a long message');
			if (buf.length < 6 + n) return;
			const body = buf.subarray(6, 6 + n).map((b, i) => b ^ buf[2 + (i & 3)]);
			if ((buf[0] & 15) === 8) return socket.destroy();
			if ((buf[0] & 15) === 1) command(socket, body.toString());
			buf = buf.subarray(6 + n);
		}
	});
	text(socket, hello());
});

async function until(what, check) {
	const end = Date.now() + 8000;
	for (;;) {
		// oxlint-disable-next-line no-await-in-loop
		if (await check()) return;
		if (Date.now() > end)
			throw new Error(`timed out: ${what} (sent: ${host.sent.join(' ')})`);
		// oxlint-disable-next-line no-await-in-loop
		await sleep(25);
	}
}
const vd = () => host.sent.filter((s) => s.startsWith('vd'));

const names = (page) => page.locator('#display-menu .option').allTextContents();
const chosen = (page) =>
	page.locator('#display-menu [aria-selected="true"]').textContent();
const label = (page) => page.locator('#display-label').textContent();
async function pick(page, name) {
	// The toolbar shows on hover.
	await page.locator('#display-btn').dispatchEvent('click');
	await page
		.locator('#display-menu .option', { hasText: name })
		.dispatchEvent('click');
}

let browser;
try {
	execFileSync(process.env.ESBUILD || 'esbuild', [
		'client=web/src/client/main.ts',
		'worker=web/src/worker.ts',
		'--bundle',
		'--target=es2022',
		'--log-level=warning',
		`--outdir=${out}`,
	]);
	server.listen(0, '127.0.0.1');
	await once(server, 'listening');
	const origin = `http://127.0.0.1:${server.address().port}`;
	browser = await chromium.launch({
		executablePath: process.env.BROWSER_BIN,
		channel: 'chromium',
	});
	const errors = [];
	/** A new viewer; `options` are the host's and the browser's. */
	async function open(options = {}, view = {}) {
		reset(options);
		const context = await browser.newContext({
			viewport: { width: 1000, height: 700 },
			...view,
		});
		const page = await context.newPage();
		page.setDefaultTimeout(8000);
		page.on('pageerror', (e) => errors.push(e.message));
		// To see that a sharper monitor alone is noticed.
		await page.addInitScript(() =>
			window.addEventListener('resize', (e) => {
				if (window.noResize) e.stopImmediatePropagation();
			})
		);
		await page.goto(origin);
		await connected(page);
		return page;
	}
	const connected = (page) =>
		until(
			'the viewer to connect',
			async () => sockets.size && !(await page.locator('#status').isVisible())
		);
	/** Until the picker says `name` and can be used. */
	const showing = (page, name) =>
		until(
			`the picker to say ${name}`,
			async () =>
				(await label(page)) === name &&
				(await page.locator('#display-btn').isEnabled()) &&
				(await connected(page), true)
		);
	const resize = { scale: 1 };

	// Never offered where it can't work, and the picker is as it was.
	for (const [why, options] of [
		['an old host', { offered: false }],
		['another system', { extra: { os: 'linux' } }],
	]) {
		// oxlint-disable-next-line no-await-in-loop
		const page = await open(options);
		// oxlint-disable-next-line no-await-in-loop
		const offered = await names(page);
		assert.deepEqual(
			offered,
			REAL.map((d) => d.name),
			why
		);
		// oxlint-disable-next-line no-await-in-loop
		await page.context().close();
	}
	{
		const page = await open({ extra: { readOnly: true } });
		assert.ok(await page.locator('#display-picker').isHidden(), 'read-only');
		assert.ok(!(await names(page)).includes('Match this window'));
		await page.context().close();
	}
	{
		const page = await open({ offered: false, displays: [REAL[0]] });
		assert.ok(await page.locator('#display-picker').isHidden());
		await page.context().close();
	}
	console.log('Offered only by a Mac that can, to viewers that may');

	// One real display is enough. Picked, resized, moved between monitors, reconnected.
	{
		const page = await open({ displays: [REAL[0]], extra: { resize } });
		await until('the ordinary resize', () => host.sent.includes('sz,1000,700'));
		assert.deepEqual(vd(), [], 'nothing is created unasked');
		await pick(page, 'Match this window');
		await showing(page, 'This window');
		assert.deepEqual(await names(page), [REAL[0].name, 'Match this window']);
		assert.equal(await chosen(page), 'Match this window');
		// Again on the new connection: the host knows viewers by it.
		await until('the new connection to ask', () => vd().length === 2);
		assert.deepEqual(new Set(vd()), new Set(['vd,1,1000,700,0']));

		for (const width of [1010, 1050, 1100, 1200])
			// oxlint-disable-next-line no-await-in-loop
			await page.setViewportSize({ width, height: 800 });
		await until('the resize', () => vd().at(-1) === 'vd,1,1200,800,0');
		await sleep(600);
		assert.equal(vd().length, 3, 'a drag is one resize, and its hello no more');

		const cdp = await page.context().newCDPSession(page);
		// Emulation tells the page of a new pixel ratio only along with a new size.
		const monitor = (deviceScaleFactor, width = 1200) =>
			cdp.send('Emulation.setDeviceMetricsOverride', {
				width,
				height: 800,
				deviceScaleFactor,
				mobile: false,
			});
		await page.evaluate(() => (window.noResize = true));
		await monitor(2, 1208);
		await until('a sharp monitor', () => vd().at(-1) === 'vd,1,1208,800,1');
		await page.evaluate(() => (window.noResize = false));
		await monitor(1.25);
		await until('125%', () => vd().at(-1) === 'vd,1,1500,1000,0');
		await monitor(1.5, 1280);
		await until('150%', () => vd().at(-1) === 'vd,1,960,600,1');

		// The network goes, for so long that the host has removed the display.
		let before = vd().length;
		host.alive = false;
		host.selected = 1;
		drop();
		await until('it to ask again', () => vd().length === before + 2);
		await showing(page, 'This window');
		assert.ok(host.alive);

		// A failed resize is told, and the display is still there.
		host.error = 'no such size';
		await monitor(1);
		const notice = page.locator('#display-notice');
		await until('the error', () => notice.isVisible());
		assert.equal(await notice.textContent(), 'no such size');
		assert.equal(await label(page), 'This window');
		host.error = undefined;
		assert.deepEqual(
			host.sent.filter((s) => s.startsWith('sz')),
			['sz,1000,700'],
			'the ordinary resizing keeps out of it'
		);

		await pick(page, 'Display 1');
		await showing(page, REAL[0].name);
		assert.equal(vd().at(-1), 'vd,0');
		await until('the ordinary resize again', () =>
			host.sent.at(-1).startsWith('sz,')
		);
		before = vd().length;
		await page.setViewportSize({ width: 900, height: 700 });
		drop();
		await sleep(300);
		await connected(page);
		await sleep(400);
		assert.equal(vd().length, before, 'left for good');
		await until('the error to go', () => notice.isHidden());
		await page.context().close();
	}
	console.log('Follows the window, reconnects and leaves');

	// To a display other than the one before, and another viewer switching away.
	{
		const page = await open();
		await pick(page, 'Match this window');
		await showing(page, 'This window');
		await pick(page, 'Display 2');
		await showing(page, 'Display 2');
		assert.equal(host.sent.at(-1), 'ds,2');

		await pick(page, 'Match this window');
		await showing(page, 'This window');
		await until('the new connection to ask', () => vd().length === 4);
		show(1);
		await showing(page, REAL[0].name);
		await sleep(400);
		assert.equal(vd().length, 4, "doesn't take the display back");

		// Or the host has removed it by then, and says so when asked for it again.
		await pick(page, 'Match this window');
		await until('the new connection to ask', () => vd().length === 6);
		await showing(page, 'This window');
		host.error = 'another viewer chose a different display';
		host.alive = false;
		show(1);
		await until('the reason', () =>
			page.locator('#display-notice').isVisible()
		);
		await showing(page, REAL[0].name);
		await page.setViewportSize({ width: 900, height: 700 });
		await sleep(400);
		assert.equal(vd().length, 7, 'asks once and leaves it');
		host.error = undefined;

		// A page opened while it's on says what is shown, and asks for nothing.
		await pick(page, 'Match this window');
		await showing(page, 'This window');
		await until('the new connection to ask', () => vd().length === 9);
		await page.reload();
		await showing(page, 'Display 3');
		await sleep(400);
		assert.equal(vd().length, 9, 'a new page starts without it');
		await page.context().close();
	}
	console.log('Leaves other viewers their choice');

	// Refused, and a host that never gets there.
	{
		const page = await open({ error: 'macOS has no virtual displays' });
		await pick(page, 'Match this window');
		await until('the error', () => page.locator('#display-notice').isVisible());
		await showing(page, REAL[0].name);
		if (shots) await page.screenshot({ path: join(shots, 'error.png') });
		host.error = undefined;
		host.answers = false;
		host.sent.length = 0;
		await pick(page, 'Match this window');
		for (let i = 0; i < 4; i++) {
			// oxlint-disable-next-line no-await-in-loop
			await until('a request', () => vd().length === Math.min(4, i + 1));
			drop();
			// oxlint-disable-next-line no-await-in-loop
			await sleep(100);
			// oxlint-disable-next-line no-await-in-loop
			await connected(page);
		}
		await sleep(300);
		assert.equal(vd().length, 4, 'gives up');
		assert.match(
			await page.locator('#display-notice').textContent(),
			/couldn't keep/
		);
		await page.context().close();
	}
	console.log('Shows errors and gives up');

	// Phones: too narrow for a Mac display, so larger but the same shape.
	{
		const page = await open(
			{ extra: { audio: true, mic: true, files: { dir: '', upload: true } } },
			{
				viewport: { width: 390, height: 844 },
				deviceScaleFactor: 3,
				isMobile: true,
				hasTouch: true,
			}
		);
		await page.locator('#display-btn').tap();
		if (shots) {
			await sleep(300);
			await page.screenshot({ path: join(shots, 'phone.png') });
		}
		const menu = await page.locator('#display-menu').boundingBox();
		assert.ok(menu.x >= 0 && menu.x + menu.width <= 390, 'the menu fits');
		await page.getByRole('option', { name: 'Match this window' }).tap();
		await showing(page, 'This window');
		assert.equal(vd()[0], 'vd,1,640,1385,1');
		if (shots) await page.screenshot({ path: join(shots, 'phone-on.png') });
		await page.context().close();
	}
	{
		const page = await open({}, { viewport: { width: 1400, height: 800 } });
		await page.mouse.move(1390, 10);
		await page.locator('#display-btn').click();
		if (shots) {
			await sleep(300);
			await page.screenshot({ path: join(shots, 'desktop.png') });
		}
		await page.getByRole('option', { name: 'Match this window' }).click();
		await showing(page, 'This window');
		await page.locator('#display-btn').dispatchEvent('click');
		if (shots) {
			await sleep(300);
			await page.screenshot({ path: join(shots, 'desktop-on.png') });
		}
		await page.context().close();
	}
	assert.deepEqual(errors, []);
	console.log('Fits phones and desktops');
} finally {
	await browser?.close();
	sockets.forEach((s) => s.destroy());
	server.close();
	rmSync(out, { recursive: true, force: true });
}
