// Clipboard from the desktop to the browser. Browsers only write the clipboard while
// the page has focus and the user has just pressed a key or clicked (Chrome asks for
// clipboard permission otherwise), so a pending write waits for the next interaction.
import type { App } from './app';

/** How long a copy shortcut waits for the desktop to report what it copied. */
const COPY_WAIT_MS = 2000;

/** Copied text with its formatting and pictures; `png` is the first picture. */
interface Rich {
	text: string;
	html: Blob;
	png: Blob | null;
}

interface Copy {
	resolve(text: Blob): void;
	reject(err: Error): void;
	text: string | null;
}

function formats({ text, html, png }: Rich) {
	const all: Record<string, Blob> = { 'text/html': html };
	if (text) all['text/plain'] = new Blob([text], { type: 'text/plain' });
	if (png) all['image/png'] = png;
	return all;
}

export function createClipboard(app: App) {
	let pending: string | Blob | Rich | null = null;
	/** Writes under way. What comes in the meantime is written after them. */
	let writing = 0;
	/** The text the desktop has on its clipboard, as far as this viewer knows. */
	let desktopText: string | null = null;
	let copy: Copy | null = null;
	/** Clipboard writes were already allowed here, so they need no recent keypress. */
	let granted = false;
	async function watchPermission() {
		try {
			const p = await navigator.permissions.query({
				name: 'clipboard-write' as PermissionName,
			});
			const update = () => {
				granted = p.state === 'granted';
				flush();
			};
			p.addEventListener('change', update);
			update();
		} catch {
			// Safari and Firefox don't know this permission.
		}
	}
	void watchPermission();

	function flush() {
		if (
			pending === null ||
			writing > 0 ||
			!navigator.clipboard ||
			(app.inIframe && !document.hasFocus()) ||
			(!granted && navigator.userActivation?.isActive === false)
		)
			return;
		void write(pending);
	}
	async function write(c: string | Blob | Rich) {
		writing++;
		try {
			if (typeof c === 'string') await navigator.clipboard.writeText(c);
			else if (typeof ClipboardItem !== 'undefined')
				await navigator.clipboard.write([
					new ClipboardItem(
						c instanceof Blob ? { 'image/png': c } : formats(c)
					),
				]);
			else return;
			if (pending === c) pending = null;
		} catch {
			// Not allowed right now (no focus); retried on the next interaction.
		} finally {
			writing--;
		}
		if (pending !== null && pending !== c) flush();
	}
	async function writeCopy(req: Copy, text: Promise<Blob>) {
		writing++;
		try {
			await navigator.clipboard.write([
				new ClipboardItem({ 'text/plain': text }),
			]);
			if (pending === req.text) pending = null;
		} catch {
			// Nothing copied, or the browser refused: text that arrived stays pending.
		} finally {
			writing--;
		}
		flush();
	}
	window.addEventListener('focus', flush);

	function cancelCopy() {
		copy?.reject(new Error('no text copied'));
		copy = null;
	}

	return {
		flush,
		/**
		 * A copy shortcut is on its way to the desktop. The keypress allows a clipboard
		 * write only for a moment (Safari: only while handling it), so the write starts
		 * now with text that arrives once the desktop reports the copy.
		 */
		expectCopy() {
			if (!navigator.clipboard?.write || typeof ClipboardItem === 'undefined')
				return;
			cancelCopy();
			let req!: Copy;
			const text = new Promise<Blob>((resolve, reject) => {
				req = { resolve, reject, text: null };
			});
			copy = req;
			const timer = setTimeout(() => {
				if (copy === req) cancelCopy();
			}, COPY_WAIT_MS);
			void writeCopy(req, text).finally(() => clearTimeout(timer));
		},
		/** Whether `text` is what the desktop has already, so pasting it needs no upload. */
		fromDesktop(text: string) {
			const same = text.replaceAll('\r\n', '\n') === desktopText;
			if (!same) desktopText = null;
			return same;
		},
		/** What the desktop has on its clipboard isn't known any more. */
		desktopChanged() {
			desktopText = null;
		},
		onRemoteText(text: string) {
			desktopText = text.replaceAll('\r\n', '\n');
			pending = text;
			if (!copy) {
				flush();
				return;
			}
			copy.text = text;
			copy.resolve(new Blob([text], { type: 'text/plain' }));
			copy = null;
		},
		/** Clipboard image message: type byte, then PNG. */
		onRemoteImage(buf: ArrayBuffer) {
			desktopText = null;
			cancelCopy();
			pending = new Blob([new Uint8Array(buf, 1)], { type: 'image/png' });
			flush();
		},
		/** Everything of the copy whose text or picture came just before. */
		onRemoteRich(buf: ArrayBuffer) {
			const size = new DataView(buf);
			const html = 9 + size.getUint32(1);
			const png = html + size.getUint32(5);
			pending = {
				text: new TextDecoder().decode(new Uint8Array(buf, 9, html - 9)),
				html: new Blob([buf.slice(html, png)], { type: 'text/html' }),
				png:
					png < buf.byteLength
						? new Blob([buf.slice(png)], { type: 'image/png' })
						: null,
			};
			flush();
		},
	};
}

export type Clipboard = ReturnType<typeof createClipboard>;
