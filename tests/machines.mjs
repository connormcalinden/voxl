// The Machines section of the settings panel and the hint while the host is gone, against a
// fake host: it says hello and answers /peers and /wake, but wakes nothing.
// ESBUILD=/path/to/esbuild BROWSER_BIN=/path/to/chrome node tests/machines.mjs
// SCREENSHOTS=folder keeps a picture of each state, at desktop and phone widths.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { chromium } from 'playwright-core';

const out = mkdtempSync(join(tmpdir(), 'voxl-machines-'));
const PC = '02:00:00:00:00:01';
const MAC = '02:00:00:00:00:02';
const EVIL = '<img src=x onerror="window.pwned=1"><b>x</b>';

/** What the fake host has and what it was asked. */
const host = {
	readOnly: false,
	/** Before this feature: no /peers. */
	old: false,
	up: true,
	putFail: null,
	wakeFail: null,
	peers: [],
	awake: {},
	self: {
		name: 'desk-pc',
		macs: [{ name: 'enp5s0', mac: PC, wired: true }],
		warnings: [],
	},
	asked: [],
};
const sockets = new Set();
const pages = {
	'/': ['text/html', () => readFileSync('web/index.html')],
	'/client.js': ['text/javascript', () => readFileSync(join(out, 'client.js'))],
	'/worker.js': ['text/javascript', () => readFileSync(join(out, 'worker.js'))],
	'/inter.woff2': ['font/woff2', () => readFileSync('web/inter.woff2')],
};
const server = createServer(async (req, res) => {
	const { pathname, search } = new URL(req.url, 'http://host');
	const answer = (status, body) => {
		res.statusCode = status;
		const json = typeof body !== 'string';
		res.setHeader('content-type', json ? 'application/json' : 'text/plain');
		res.end(json ? JSON.stringify(body) : body);
	};
	if (pathname in pages) {
		res.setHeader('content-type', pages[pathname][0]);
		return res.end(pages[pathname][1]());
	}
	if (pathname !== '/peers' && pathname !== '/wake') return answer(404, '');
	const parts = [];
	for await (const part of req) parts.push(part);
	const text = Buffer.concat(parts).toString();
	host.asked.push({
		what: `${req.method} ${pathname}${search}`,
		body: text && JSON.parse(text),
	});
	if (host.old) return answer(404, '');
	if (host.readOnly) return answer(403, { error: 'not for read-only viewers' });
	if (req.method !== 'GET')
		assert.equal(req.headers['content-type'], 'application/json');
	if (pathname === '/wake')
		return host.wakeFail ? answer(...host.wakeFail) : answer(200, { sent: 12 });
	if (req.method === 'PUT') {
		if (host.putFail) return answer(...host.putFail);
		host.peers = JSON.parse(text);
		return answer(200, { peers: host.peers });
	}
	answer(200, {
		peers: host.peers.map((p) => ({
			url: null,
			...p,
			awake: host.awake[p.name],
		})),
		self: host.self,
	});
});
/** One unmasked text frame. */
function frame(m) {
	const body = Buffer.from(JSON.stringify(m));
	const head =
		body.length < 126
			? [0x81, body.length]
			: [0x81, 126, body.length >> 8, body.length & 255];
	return Buffer.concat([Buffer.from(head), body]);
}
const hello = () =>
	frame({
		t: 'hello',
		w: 1200,
		h: 800,
		viewer: '',
		audio: false,
		readOnly: host.readOnly,
	});
server.on('upgrade', (req, socket) => {
	socket.on('error', () => {});
	if (!host.up) return socket.destroy();
	const accept = createHash('sha1')
		.update(
			req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
		)
		.digest('base64');
	socket.write(
		`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`
	);
	socket.write(hello());
	sockets.add(socket);
	const ping = setInterval(
		() => socket.write(frame({ t: 'ping', s: 1 })),
		1000
	);
	socket.on('data', () => {});
	socket.on('close', () => {
		clearInterval(ping);
		sockets.delete(socket);
	});
});
function goDown() {
	host.up = false;
	for (const s of sockets) s.destroy();
}
const asked = (what) => host.asked.filter((a) => a.what === what);

const open = async (page) => {
	if (page.viewportSize().width > 600)
		await page.mouse.move(page.viewportSize().width - 20, 12);
	else
		await page.evaluate(() =>
			document.querySelector('#tools').classList.add('show')
		);
	await page.click('#settings-btn');
	await page.waitForSelector('#settings', { state: 'visible' });
};
const row = (page, name) =>
	page
		.locator('.machine')
		.filter({ has: page.getByText(name, { exact: true }) });
const state = (page, name, text) =>
	row(page, name).locator('.state').getByText(text, { exact: true }).waitFor();
async function picture(page, name) {
	assert.ok(
		await page.evaluate(() => {
			const p = document.querySelector('#settings');
			return p.scrollWidth <= p.clientWidth;
		}),
		`${name}: the panel scrolls sideways`
	);
	if (!process.env.SCREENSHOTS) return;
	for (const [size, viewport] of Object.entries({
		desktop: { width: 1200, height: 900 },
		phone: { width: 360, height: 740 },
	})) {
		// oxlint-disable-next-line no-await-in-loop
		await page.setViewportSize(viewport);
		// oxlint-disable-next-line no-await-in-loop
		await page.evaluate(() =>
			document.querySelector('#machines').scrollIntoView({ block: 'end' })
		);
		// oxlint-disable-next-line no-await-in-loop
		await page.screenshot({
			path: join(process.env.SCREENSHOTS, `${name}-${size}.png`),
		});
	}
	await page.setViewportSize({ width: 1200, height: 900 });
}

let browser;
try {
	execFileSync(process.env.ESBUILD || 'esbuild', [
		'client=web/src/client/main.ts',
		'worker=web/src/worker.ts',
		'--bundle',
		'--format=iife',
		'--target=es2022',
		'--log-level=warning',
		`--outdir=${out}`,
	]);
	await new Promise((done) => server.listen(0, '127.0.0.1', done));
	const origin = `http://127.0.0.1:${server.address().port}`;
	browser = await chromium.launch({
		executablePath: process.env.BROWSER_BIN,
		args: ['--disable-background-networking'],
	});
	const errors = [];
	async function visit(options = {}, path = '/') {
		const context = await browser.newContext({
			viewport: { width: 1200, height: 900 },
			permissions: ['clipboard-read', 'clipboard-write'],
			...options,
		});
		const page = await context.newPage();
		page.setDefaultTimeout(8000);
		page.on('pageerror', (e) => errors.push(e.message));
		await page.clock.install();
		await page.goto(origin + path);
		await page.waitForSelector('#status', { state: 'hidden' });
		return page;
	}
	// Nothing is asked before the panel opens, and a password in the address goes along.
	let page = await visit({}, '/?token=secret');
	await page.waitForTimeout(300);
	assert.deepEqual(host.asked, []);
	await open(page);
	await page.waitForSelector('#machines', { state: 'visible' });
	assert.equal(host.asked[0].what, 'GET /peers?token=secret');
	await page.context().close();
	console.log('Asking only once the panel is open passed');

	host.self.warnings = [
		'Wake-on-LAN is off for enp5s0. To turn it on, run `sudo ethtool -s enp5s0 wol g` on it.',
	];
	page = await visit();
	await open(page);
	await page.waitForSelector('#machines-empty', { state: 'visible' });
	assert.equal(await page.textContent('#machine-self-name'), 'desk-pc');
	assert.equal(await page.locator('#machine-warnings li').count(), 1);
	assert.equal(
		await page.textContent('#machine-warnings code'),
		'sudo ethtool -s enp5s0 wol g'
	);
	await page.click('#machine-self button');
	await page.getByText('Copied').waitFor();
	assert.equal(await page.evaluate(() => navigator.clipboard.readText()), PC);
	await picture(page, '1-empty');

	// Adding, with the keyboard alone and an address pasted in another notation.
	await page.focus('#machine-add');
	await page.keyboard.press('Enter');
	assert.equal(
		await page.evaluate(() => document.activeElement.id),
		'machine-name'
	);
	await picture(page, '2-add');
	await page.keyboard.press('Enter');
	assert.equal(
		await page.textContent('#machine-form-error'),
		'Give it a name.'
	);
	await page.keyboard.type('Studio Mac');
	await page.keyboard.press('Tab');
	await page.keyboard.type('02-00-00');
	await page.keyboard.press('Enter');
	assert.match(await page.textContent('#machine-form-error'), /six pairs/);
	assert.equal(await page.getAttribute('#machine-mac', 'aria-invalid'), 'true');
	await picture(page, '3-add-error');
	await page.fill('#machine-mac', '01:00:5e:00:00:01');
	await page.keyboard.press('Enter');
	assert.match(await page.textContent('#machine-form-error'), /one machine/);
	await page.evaluate(() => navigator.clipboard.writeText('02-00-00-00-00-02'));
	await page.fill('#machine-mac', '');
	await page.keyboard.press('Control+V');
	await page.keyboard.press('Tab');
	for (const bad of ['mac.example', 'javascript:alert(1)']) {
		// oxlint-disable-next-line no-await-in-loop
		await page.fill('#machine-url', bad);
		// oxlint-disable-next-line no-await-in-loop
		await page.keyboard.press('Enter');
		// oxlint-disable-next-line no-await-in-loop
		assert.match(await page.textContent('#machine-form-error'), /http:/);
	}
	assert.deepEqual(asked('PUT /peers'), []);
	// A pasted sign-in link is stored without its password.
	await page.fill(
		'#machine-url',
		'https://me:pw@mac.example:6901/voxl/?token=t#x'
	);
	host.awake['Studio Mac'] = false;
	await page.keyboard.press('Enter');
	await state(page, 'Studio Mac', 'Not answering');
	const mac = {
		name: 'Studio Mac',
		mac: MAC,
		url: 'https://mac.example:6901/voxl/',
	};
	assert.deepEqual(asked('PUT /peers').at(-1).body, [mac]);
	assert.equal(await page.isVisible('#machine-form'), false);
	const link = row(page, 'Studio Mac').getByText('Open');
	assert.equal(await link.getAttribute('href'), mac.url);
	assert.equal(await link.getAttribute('target'), '_blank');
	assert.match(await link.getAttribute('rel'), /noopener/);
	console.log('Copying this address and adding a machine passed');

	// Waking: polls until it answers, only while the panel is open.
	await row(page, 'Studio Mac').getByText('Wake', { exact: true }).click();
	await state(page, 'Studio Mac', 'Waking…');
	assert.deepEqual(asked('POST /wake').at(-1).body, { name: 'Studio Mac' });
	await picture(page, '4-waking');
	let before = asked('GET /peers').length;
	await page.clock.runFor(3500);
	await page.waitForTimeout(200);
	assert.ok(asked('GET /peers').length > before);
	await page.keyboard.press('Escape');
	await page.waitForSelector('#settings', { state: 'hidden' });
	before = asked('GET /peers').length;
	await page.clock.runFor(10_000);
	await page.waitForTimeout(200);
	assert.equal(asked('GET /peers').length, before);
	host.awake['Studio Mac'] = true;
	await open(page);
	await state(page, 'Studio Mac', 'Awake');
	await page.getByText('Studio Mac is awake.').waitFor();
	assert.ok(await page.locator('.machine a.ready').isVisible());
	await picture(page, '5-awake');
	// One that never answers.
	host.awake['Studio Mac'] = false;
	await row(page, 'Studio Mac').getByText('Wake', { exact: true }).click();
	await state(page, 'Studio Mac', 'Waking…');
	await page.clock.fastForward(91_000);
	await page.getByText(/^No answer after 90 seconds/).waitFor();
	await state(page, 'Studio Mac', 'Not answering');
	await picture(page, '6-no-answer');
	host.wakeFail = [429, { error: 'too many wake requests: try again in 3 s' }];
	await row(page, 'Studio Mac').getByText('Wake', { exact: true }).click();
	await page.getByText(/^Too many wake requests/).waitFor();
	host.wakeFail = null;
	console.log('Waking, giving up and being refused passed');

	// Editing keeps what another page added meanwhile; Escape leaves only the form.
	const other = {
		name: EVIL,
		mac: '02:00:00:00:00:03',
		url: 'javascript:window.pwned=1',
	};
	host.peers.push(other);
	await row(page, 'Studio Mac').getByText('Edit').click();
	assert.equal(await page.inputValue('#machine-mac'), MAC);
	await page.keyboard.press('Escape');
	assert.equal(await page.isVisible('#machine-form'), false);
	assert.ok(await page.isVisible('#settings'));
	assert.equal(
		await page.evaluate(() =>
			document.activeElement.getAttribute('aria-label')
		),
		'Edit Studio Mac'
	);
	await page.keyboard.press('Enter');
	await page.fill('#machine-name', 'Laptop');
	await picture(page, '7-edit');
	host.putFail = [409, { error: 'peers.json: machine 2: it needs a name' }];
	await page.click('#machine-save');
	await page
		.locator('#machine-form-error')
		.getByText(/needs a name/)
		.waitFor();
	host.putFail = null;
	await page.click('#machine-save');
	await row(page, 'Laptop').waitFor();
	assert.deepEqual(asked('PUT /peers').at(-1).body, [
		{ ...mac, name: 'Laptop' },
		other,
	]);
	// Text from the file stays text, and only web pages can be opened.
	await row(page, EVIL).waitFor();
	assert.equal(await page.locator('#machines img, #machines b').count(), 0);
	assert.equal(await row(page, EVIL).getByText('Open').isVisible(), false);
	assert.equal(await page.evaluate(() => window.pwned), undefined);
	await state(page, EVIL, 'State unknown');
	await picture(page, '8-long-name');
	await row(page, EVIL).getByText('Edit').click();
	await page.fill('#machine-name', 'LAPTOP');
	await page.fill('#machine-url', '');
	await page.keyboard.press('Enter');
	assert.match(await page.textContent('#machine-form-error'), /already/);
	await page.click('#machine-remove');
	await page.locator('#machine-remove').getByText('Really remove?').waitFor();
	await page.click('#machine-remove');
	await row(page, EVIL).waitFor({ state: 'detached' });
	assert.deepEqual(host.peers, [{ ...mac, name: 'Laptop' }]);
	console.log('Editing, removing and hostile text passed');

	// The host goes. A short gap gets no hint; a long one does, until it's back.
	await page.keyboard.press('Escape');
	await open(page);
	await row(page, 'Laptop').waitFor();
	goDown();
	await page.getByText('Reconnecting…').waitFor();
	assert.ok(
		await row(page, 'Laptop').getByText('Wake', { exact: true }).isDisabled()
	);
	assert.ok(await page.isDisabled('#machine-add'));
	await picture(page, '10-disconnected');
	await page.keyboard.press('Escape');
	await page.clock.runFor(5000);
	assert.equal(await page.isVisible('#wake-hint'), false);
	await page.clock.runFor(6000);
	await page.waitForSelector('#wake-hint', { state: 'visible' });
	await picture(page, '11-gone');
	before = host.asked.length;
	host.up = true;
	await page.waitForSelector('#wake-hint', { state: 'hidden' });
	await page.waitForSelector('#status', { state: 'hidden' });
	assert.equal(host.asked.length, before);
	console.log('Losing the host and its return passed');

	// Reconnecting to a host that is read-only or older hides the section.
	await open(page);
	await row(page, 'Laptop').waitFor();
	host.readOnly = true;
	for (const s of sockets) s.write(hello());
	await page.waitForSelector('#machines', { state: 'hidden' });
	await page.context().close();
	before = host.asked.length;
	page = await visit();
	await open(page);
	await page.waitForTimeout(200);
	assert.equal(await page.isVisible('#machines'), false);
	assert.equal(host.asked.length, before);
	await page.context().close();
	host.readOnly = false;
	host.old = true;
	page = await visit();
	await open(page);
	await page.waitForTimeout(300);
	assert.equal(host.asked.length, before + 1);
	assert.equal(await page.isVisible('#machines'), false);
	await page.context().close();
	host.old = false;
	console.log('Read-only viewers and older hosts passed');

	// A phone: by touch, and the form fits.
	host.peers.push({
		name: 'Attic server with quite a long name',
		mac: '02:00:00:00:00:04',
	});
	host.self.macs.push({
		name: 'wlan0',
		mac: '02:00:00:00:00:05',
		wired: false,
	});
	page = await visit({
		viewport: { width: 340, height: 640 },
		hasTouch: true,
		isMobile: true,
	});
	await page.evaluate(() =>
		document.querySelector('#tools').classList.add('show', 'touch')
	);
	await page.tap('#settings-btn');
	await row(page, 'Laptop').waitFor();
	await row(page, 'Laptop').scrollIntoViewIfNeeded();
	const shot = async (name) => {
		assert.ok(
			await page.evaluate(() => {
				const p = document.querySelector('#settings');
				return p.scrollWidth <= p.clientWidth;
			})
		);
		if (process.env.SCREENSHOTS)
			await page.screenshot({
				path: join(process.env.SCREENSHOTS, name + '.png'),
			});
	};
	await shot('12-touch-list');
	await row(page, 'Attic server with quite a long name')
		.getByText('Wake', { exact: true })
		.tap();
	await page.getByText(/Add its Voxl address/).waitFor();
	await page.tap('#machine-add');
	await page.waitForSelector('#machine-form', { state: 'visible' });
	assert.ok(
		await page.evaluate(() => {
			const r = document.querySelector('#machine-name').getBoundingClientRect();
			return r.top > 0 && r.bottom < innerHeight;
		})
	);
	await shot('13-touch-form');
	assert.deepEqual(errors, []);
	console.log('Phone layout passed');
} finally {
	await browser?.close();
	for (const s of sockets) s.destroy();
	server.close();
	rmSync(out, { recursive: true, force: true });
}
