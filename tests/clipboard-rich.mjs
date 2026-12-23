// Copied text with formatting and pictures reaching the browser's clipboard. Runs the
// viewer's clipboard code in a headless browser, which has a clipboard of its own.
// ESBUILD=/path/to/esbuild BROWSER_BIN=/path/to/chrome node tests/clipboard-rich.mjs
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createServer } from 'node:http';
import { chromium } from 'playwright-core';

const bundle = execFileSync(
	process.env.ESBUILD || 'esbuild',
	[
		'web/src/client/clipboard.ts',
		'--bundle',
		'--format=iife',
		'--global-name=voxl',
		'--target=es2022',
	],
	{ encoding: 'utf8' }
);
// The clipboard needs a secure origin.
const server = createServer((_, res) => {
	res.setHeader('content-type', 'text/html');
	res.end('<div id="edit" contenteditable></div>');
});
await new Promise((done) => server.listen(0, '127.0.0.1', done));
const browser = await chromium.launch({
	executablePath: process.env.BROWSER_BIN,
	channel: 'chromium',
});
try {
	const context = await browser.newContext({
		permissions: ['clipboard-read', 'clipboard-write'],
	});
	const page = await context.newPage();
	await page.goto(`http://127.0.0.1:${server.address().port}/`);
	await page.addScriptTag({ content: bundle });
	await page.evaluate(() => {
		window.clipboard = window.voxl.createClipboard({ inIframe: false });
		window.picture = async (color) => {
			const c = new OffscreenCanvas(40, 20);
			const ctx = c.getContext('2d');
			ctx.fillStyle = color;
			ctx.fillRect(0, 0, 40, 20);
			const png = await c.convertToBlob({ type: 'image/png' });
			return new Uint8Array(await png.arrayBuffer());
		};
		window.url = (b) =>
			`data:image/png;base64,${btoa(String.fromCharCode(...b))}`;
		/** As src/rich.rs writes it. */
		window.rich = (text, html, png = new Uint8Array()) => {
			const [t, h] = [text, html].map((s) => new TextEncoder().encode(s));
			const buf = new Uint8Array(9 + t.length + h.length + png.length);
			buf[0] = 0x08;
			new DataView(buf.buffer).setUint32(1, t.length);
			new DataView(buf.buffer).setUint32(5, h.length);
			buf.set(t, 9);
			buf.set(h, 9 + t.length);
			buf.set(png, 9 + t.length + h.length);
			return buf.buffer;
		};
		window.read = async () => {
			const [item] = await navigator.clipboard.read();
			const get = async (type) =>
				item.types.includes(type) ? (await item.getType(type)).text() : null;
			return {
				types: item.types.toSorted(),
				text: await get('text/plain'),
				html: await get('text/html'),
			};
		};
		window.until = async (type, text) => {
			for (let i = 0; i < 100; i++) {
				// oxlint-disable-next-line no-await-in-loop
				const now = await window.read().catch(() => null);
				if (now?.types.includes(type) && (now.text ?? '') === text) return now;
				// oxlint-disable-next-line no-await-in-loop
				await new Promise((done) => setTimeout(done, 20));
			}
			throw new Error(`no ${type}: ${JSON.stringify(await window.read())}`);
		};
	});

	// The text comes first and is there at once; everything follows. With and without a copy
	// shortcut waiting for it, and with no time between the two.
	for (const shortcut of [false, true]) {
		// oxlint-disable-next-line no-await-in-loop
		const got = await page.evaluate(async (waiting) => {
			const { clipboard, picture, rich, until, url } = window;
			const [red, blue] = [await picture('red'), await picture('blue')];
			const text = `caf\u00e9 ${waiting}`;
			const html = `<p>caf\u00e9 <b>${waiting}</b></p><img src="${url(red)}"><img src="${url(blue)}">`;
			if (waiting) clipboard.expectCopy();
			clipboard.onRemoteText(text);
			clipboard.onRemoteRich(rich(text, html, red));
			const now = await until('image/png', text);
			const doc = new DOMParser().parseFromString(now.html, 'text/html');
			return {
				types: now.types,
				bold: doc.querySelector('b')?.textContent,
				pictures: [...doc.images].map((i) =>
					[url(red), url(blue)].indexOf(i.src)
				),
			};
		}, shortcut);
		assert.deepEqual(got, {
			types: ['image/png', 'text/html', 'text/plain'],
			bold: String(shortcut),
			pictures: [0, 1],
		});
	}
	await page.click('#edit');
	await page.keyboard.press('Control+V');
	await page.waitForFunction(
		() => document.querySelectorAll('#edit img').length === 2
	);
	console.log('Text and pictures arrive and paste together');

	// Plain text copied next replaces all of it.
	const plain = await page.evaluate(async () => {
		window.clipboard.onRemoteText('plain');
		return window.until('text/plain', 'plain');
	});
	assert.deepEqual(plain.types, ['text/plain']);
	// Formatting alone, then pictures alone.
	const others = await page.evaluate(async () => {
		const { clipboard, rich, until, picture } = window;
		clipboard.onRemoteText('bold');
		clipboard.onRemoteRich(rich('bold', '<b>bold</b>'));
		const formatted = await until('text/html', 'bold');
		clipboard.onRemoteRich(
			rich('', '<img src="data:,">', await picture('red'))
		);
		return [formatted.types, (await until('image/png', '')).types];
	});
	assert.deepEqual(others, [
		['text/html', 'text/plain'],
		['image/png', 'text/html'],
	]);
	console.log('Plain text, formatting and pictures replace each other');

	// Pasting back what the desktop has must not replace it with plain text there.
	const same = await page.evaluate(() => {
		const { clipboard, rich } = window;
		clipboard.onRemoteText('a\r\nb');
		clipboard.onRemoteRich(rich('a\r\nb', '<b>a</b>'));
		const seen = [
			clipboard.fromDesktop('a\nb'),
			clipboard.fromDesktop('other'),
		];
		// It was replaced by that other text.
		seen.push(clipboard.fromDesktop('a\nb'));
		clipboard.onRemoteText('c');
		clipboard.desktopChanged();
		seen.push(clipboard.fromDesktop('c'));
		return seen;
	});
	assert.deepEqual(same, [true, false, false, false]);
	console.log('What the desktop already has is not uploaded again');
} finally {
	await browser.close();
	server.close();
}
