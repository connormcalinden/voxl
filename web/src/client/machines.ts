// The "Machines" section of the settings panel: this machine's MAC address, and the machines
// it can wake (GET/PUT /peers and POST /wake, src/wake/api.rs). Names, addresses and messages
// come from a file on the host, so they only ever reach the page as text.
import type { App } from './app';
import { el } from './app';

interface Peer {
	name: string;
	mac: string;
	url?: string | null;
	/** Whether something answered at `url`. Missing when the host couldn't check. */
	awake?: boolean | null;
}
interface Machines {
	peers: Peer[];
	self?: {
		name?: string;
		macs?: { name: string; mac: string; wired: boolean }[];
		warnings?: string[];
	};
}
interface Row {
	peer: Peer;
	item: HTMLLIElement;
	name: HTMLElement;
	state: HTMLElement;
	mac: HTMLElement;
	wake: HTMLButtonElement;
	open: HTMLAnchorElement;
	edit: HTMLButtonElement;
	note: HTMLElement;
	/** Until when to look for it after Wake; 0 when not waiting. */
	until: number;
	sending: boolean;
}

const WAKE_LIMIT = 90_000;
const POLL = 3000;
/** Shorter gaps are a restart or a network blip, not a machine asleep. */
const GONE = 10_000;
const MAX_PEERS = 32;

// The password from a sign-in link (/?token=...), passed on as the socket gets it.
const token = new URLSearchParams(location.search).get('token');
const api = (path: string) =>
	token ? `${path}?${new URLSearchParams({ token })}` : path;

/** A failure in words for the person at the page. */
class Refused extends Error {
	constructor(
		message: string,
		/** The HTTP status; 0 when there was no answer. */
		readonly status = 0
	) {
		super(message);
	}
}

async function call(path: string, method?: 'PUT' | 'POST', body?: unknown) {
	let r: Response;
	let text: string;
	try {
		r = await fetch(api(path), {
			cache: 'no-store',
			signal: AbortSignal.timeout(8000),
			...(method && {
				method,
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify(body),
			}),
		});
		text = await r.text();
	} catch {
		throw new Refused('This machine isn’t answering. Try again.');
	}
	let json: unknown;
	try {
		json = JSON.parse(text);
	} catch {}
	if (r.ok) return json;
	const error = (json as { error?: unknown } | undefined)?.error;
	throw new Refused(
		typeof error === 'string' && error
			? error[0].toUpperCase() + error.slice(1, 300)
			: `This machine refused (error ${r.status}).`,
		r.status
	);
}

/** Any usual way to write a MAC address, as aa:bb:cc:dd:ee:ff. */
function parseMac(s: string) {
	const hex = s.trim().replace(/[\s:.-]/g, '');
	return /^[0-9a-f]{12}$/i.test(hex)
		? hex.toLowerCase().match(/../g)!.join(':')
		: null;
}
/** Only web pages: a hand-edited file could hold a javascript: address. */
function webUrl(s?: string | null) {
	try {
		const url = new URL(s ?? '');
		return /^https?:$/.test(url.protocol) ? url : null;
	} catch {
		return null;
	}
}
const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();

function make<K extends keyof HTMLElementTagNameMap>(
	tag: K,
	className = '',
	text = ''
) {
	const e = document.createElement(tag);
	e.className = className;
	e.textContent = text;
	return e;
}
function button(text: string, label = text) {
	const b = make('button', '', text);
	b.type = 'button';
	b.setAttribute('aria-label', label);
	return b;
}
/** Leaves unchanged text alone, so screen readers don't repeat it. */
function say(e: HTMLElement, text: string, error = false) {
	if (e.textContent !== text) e.textContent = text;
	e.hidden = !text;
	e.classList.toggle('error', error);
}

export function createMachines(app: App) {
	const panel = el<HTMLDialogElement>('settings');
	const section = el('machines');
	const self = el('machine-self');
	const warnings = el('machine-warnings');
	const list = el('machine-list');
	const problem = el('machines-error');
	const add = el<HTMLButtonElement>('machine-add');
	const form = el<HTMLFormElement>('machine-form');
	const name = el<HTMLInputElement>('machine-name');
	const mac = el<HTMLInputElement>('machine-mac');
	const url = el<HTMLInputElement>('machine-url');
	const formError = el('machine-form-error');
	const remove = el<HTMLButtonElement>('machine-remove');
	const save = el<HTMLButtonElement>('machine-save');
	const hint = el('wake-hint');

	const rows = new Map<string, Row>();
	/** The machine being edited; null while adding one. */
	let editing: string | null = null;
	let online = false;
	let shownSelf: string | undefined;
	let saving = false;
	let generation = 0;
	let poll: number | undefined;
	let goneSince = 0;
	let goneTimer: number | undefined;

	function drawSelf(m: Machines) {
		// Looking again shouldn't take the focus off a Copy button.
		const now = JSON.stringify(m.self);
		if (now === shownSelf) return;
		shownSelf = now;
		el('machine-self-name').textContent = m.self?.name || 'This machine';
		const all = m.self?.macs ?? [];
		// Wake-on-LAN works best over a cable.
		const macs = [
			...all.filter((card) => card.wired),
			...all.filter((card) => !card.wired),
		];
		self.replaceChildren(
			...macs.map((card) => {
				const line = make('div', 'line');
				const text = make('div', 'mac-line');
				const address = make('code', '', card.mac);
				text.append(
					address,
					make(
						'span',
						'',
						`MAC address · ${card.name}, ${card.wired ? 'wired' : 'Wi-Fi'}`
					)
				);
				const copy = button('Copy', `Copy MAC address ${card.mac}`);
				copy.addEventListener('click', async () => {
					try {
						await navigator.clipboard.writeText(card.mac);
						copy.textContent = 'Copied';
					} catch {
						getSelection()?.selectAllChildren(address);
						copy.textContent = 'Selected, now copy it';
					}
					setTimeout(() => (copy.textContent = 'Copy'), 2500);
				});
				line.append(text, copy);
				return line;
			})
		);
		if (!macs.length)
			self.append(
				make('span', '', 'No network card found that could wake this machine.')
			);
		warnings.replaceChildren(
			...(m.self?.warnings ?? []).map((w) => {
				const line = make('li');
				// Commands to run are between backquotes.
				line.append(
					...w.split('`').map((t, i) => (i % 2 ? make('code', '', t) : t))
				);
				return line;
			})
		);
		warnings.hidden = !warnings.childElementCount;
	}

	function createRow(peer: Peer) {
		const item = make('li', 'machine');
		const top = make('div', 'line');
		const bottom = make('div', 'line');
		const buttons = make('div', 'buttons');
		const row: Row = {
			peer,
			item,
			name: make('strong', '', peer.name),
			state: make('span', 'state'),
			mac: make('code'),
			wake: button('Wake', `Wake ${peer.name}`),
			open: make('a', 'button', 'Open'),
			edit: button('Edit', `Edit ${peer.name}`),
			note: make('p', 'note'),
			until: 0,
			sending: false,
		};
		row.name.title = peer.name;
		row.note.setAttribute('role', 'status');
		row.open.target = '_blank';
		row.open.rel = 'noopener noreferrer';
		row.open.setAttribute('aria-label', `Open ${peer.name} in a new tab`);
		row.wake.addEventListener('click', () => void wake(row));
		row.edit.addEventListener('click', () => edit(row));
		top.append(row.name, row.state);
		buttons.append(row.wake, row.open, row.edit);
		bottom.append(row.mac, buttons);
		item.append(top, bottom, row.note);
		return row;
	}

	function drawRow(row: Row) {
		const { peer } = row;
		const waiting = row.until > 0;
		const awake = peer.awake === true;
		const state = waiting
			? 'waking'
			: awake
				? 'awake'
				: peer.awake === false
					? 'asleep'
					: 'unknown';
		row.state.className = 'state ' + state;
		row.state.textContent = {
			waking: 'Waking…',
			awake: 'Awake',
			// It may as well be off, or its Voxl may not be running.
			asleep: 'Not answering',
			unknown: 'State unknown',
		}[state];
		row.mac.textContent = peer.mac;
		row.wake.disabled = !online || row.sending || waiting;
		row.edit.disabled = !online || saving;
		const target = webUrl(peer.url);
		row.open.hidden = !target;
		if (target) row.open.href = target.href;
		else row.open.removeAttribute('href');
	}

	function draw() {
		for (const row of rows.values()) drawRow(row);
		el('machines-empty').hidden = rows.size > 0;
		add.hidden = !form.hidden;
		add.disabled = !online || rows.size >= MAX_PEERS;
		remove.disabled = save.disabled = !online || saving;
	}

	/** Updates rows in place: replacing them would lose the focus and an open form. */
	function drawPeers(peers: Peer[]) {
		for (const [key, row] of rows) {
			if (peers.some((p) => p.name === key)) continue;
			// Removed elsewhere while it was being edited: saving adds it again.
			if (row.item.contains(form)) placeForm(null);
			row.item.remove();
			rows.delete(key);
		}
		peers.forEach((peer, i) => {
			let row = rows.get(peer.name);
			if (!row) {
				row = createRow(peer);
				rows.set(peer.name, row);
			}
			row.peer = peer;
			if (list.children[i] !== row.item)
				list.insertBefore(row.item, list.children[i] ?? null);
			if (row.until && peer.awake) {
				row.until = 0;
				say(row.note, `${peer.name} is awake.`);
				row.open.classList.add('ready');
			}
		});
		draw();
	}

	/** Gets the list. Nothing shows until a host has answered with one. */
	async function refresh() {
		const mine = ++generation;
		clearTimeout(poll);
		try {
			const m = (await call('peers')) as Machines | undefined;
			if (mine !== generation) return;
			if (!Array.isArray(m?.peers)) {
				section.hidden = true;
				return;
			}
			drawSelf(m);
			drawPeers(m.peers);
			say(problem, '');
			section.hidden = false;
		} catch (err) {
			if (mine !== generation) return;
			const { status, message } = err as Refused;
			// An older host has no such page, and may not let this viewer see it.
			if ([401, 403, 404, 405].includes(status)) section.hidden = true;
			else if (!section.hidden && !waiting().length)
				say(problem, message, true);
		}
		watch();
	}
	const waiting = () => [...rows.values()].filter((r) => r.until);

	/** Looks again while a machine is waking and someone is looking at the panel. */
	function watch() {
		clearTimeout(poll);
		for (const row of waiting()) {
			if (Date.now() < row.until) continue;
			row.until = 0;
			say(
				row.note,
				'No answer after 90 seconds. Check that waking over the network is switched on there, and that it’s on the same network as this machine.',
				true
			);
			drawRow(row);
		}
		if (waiting().length && panel.open && online)
			poll = setTimeout(() => void refresh(), POLL);
	}

	async function wake(row: Row) {
		row.sending = true;
		row.open.classList.remove('ready');
		say(row.note, '');
		drawRow(row);
		try {
			await call('wake', 'POST', { name: row.peer.name });
			if (webUrl(row.peer.url)) {
				row.until = Date.now() + WAKE_LIMIT;
				say(
					row.note,
					'Wake signal sent. Waiting up to 90 seconds for an answer.'
				);
			} else
				say(
					row.note,
					'Wake signal sent. Add its Voxl address to see here when it’s awake.'
				);
		} catch (err) {
			say(row.note, (err as Error).message, true);
		}
		row.sending = false;
		drawRow(row);
		watch();
	}

	/** Puts the form under the machine it edits, or at the end of the list. */
	function placeForm(row: Row | null) {
		if (row) row.item.append(form);
		else list.after(form);
		for (const r of rows.values())
			r.item.classList.toggle('editing', !!row && r === row);
	}
	function openForm(row: Row | null) {
		editing = row?.peer.name ?? null;
		name.value = row?.peer.name ?? '';
		mac.value = row?.peer.mac ?? '';
		url.value = row?.peer.url ?? '';
		remove.hidden = !row;
		remove.textContent = 'Remove';
		save.textContent = row ? 'Save' : 'Add';
		formProblem('');
		placeForm(row);
		form.hidden = false;
		draw();
		form.scrollIntoView({ block: 'nearest' });
		name.focus();
	}
	const edit = (row: Row) => openForm(row);
	function closeForm() {
		const row = editing === null ? undefined : rows.get(editing);
		form.hidden = true;
		placeForm(null);
		editing = null;
		draw();
		(row?.edit ?? add).focus();
	}
	function formProblem(text: string, field?: HTMLInputElement) {
		say(formError, text, true);
		for (const input of [name, mac, url]) {
			if (input === field) input.setAttribute('aria-invalid', 'true');
			else input.removeAttribute('aria-invalid');
		}
		field?.focus();
	}

	/** Changes the list as it is on the host now: another page may have changed it since. */
	async function change(update: (peers: Peer[]) => Peer[]) {
		saving = true;
		formProblem('');
		draw();
		try {
			const now = (await call('peers')) as Machines | undefined;
			if (!Array.isArray(now?.peers))
				throw new Refused('This machine has no list of machines.');
			const peers = update(now.peers);
			await call(
				'peers',
				'PUT',
				// `awake` isn't part of the list.
				peers.map((p) => ({
					name: p.name,
					mac: p.mac,
					...(p.url ? { url: p.url } : {}),
				}))
			);
			// Not the host's answer to an earlier question.
			generation++;
			saving = false;
			closeForm();
			drawPeers(peers);
			void refresh();
		} catch (err) {
			saving = false;
			formProblem((err as Error).message);
			draw();
		}
	}

	function submit() {
		if (saving || !online) return;
		const peer: Peer = { name: name.value.trim(), mac: '' };
		if (!peer.name) return formProblem('Give it a name.', name);
		const address = parseMac(mac.value);
		if (!address)
			return formProblem(
				'A MAC address has six pairs of digits and letters, like 3c:22:fb:01:9a:7e.',
				mac
			);
		// The first byte's lowest bit marks an address for a group of machines.
		if (parseInt(address.slice(0, 2), 16) & 1 || !/[1-9a-f]/.test(address))
			return formProblem('That isn’t one machine’s MAC address.', mac);
		peer.mac = address;
		if (url.value.trim()) {
			const page = webUrl(url.value.trim());
			if (!page)
				return formProblem(
					'Start the Voxl address with http:// or https://.',
					url
				);
			// A pasted sign-in link has the password in the parts left out here.
			peer.url = page.origin + page.pathname;
		}
		const before = editing;
		const taken = (peers: Iterable<Peer>) =>
			[...peers].some((p) => p.name !== before && same(p.name, peer.name));
		const duplicate = `There’s already a machine called ${peer.name}.`;
		if (taken([...rows.values()].map((r) => r.peer)))
			return formProblem(duplicate, name);
		void change((peers) => {
			if (taken(peers)) throw new Refused(duplicate);
			return peers.some((p) => p.name === before)
				? peers.map((p) => (p.name === before ? peer : p))
				: [...peers, peer];
		});
	}

	add.addEventListener('click', () => openForm(null));
	el('machine-cancel').addEventListener('click', closeForm);
	form.addEventListener('submit', (e) => {
		e.preventDefault();
		submit();
	});
	form.addEventListener('keydown', (e) => {
		if (e.key !== 'Escape' || e.isComposing) return;
		// Out of the form first, not out of the whole panel.
		e.preventDefault();
		closeForm();
	});
	remove.addEventListener('click', () => {
		if (remove.textContent === 'Remove') {
			remove.textContent = 'Really remove?';
			return;
		}
		const gone = editing;
		void change((peers) => peers.filter((p) => p.name !== gone));
	});
	remove.addEventListener('blur', () => (remove.textContent = 'Remove'));
	panel.addEventListener('close', () => clearTimeout(poll));

	/** Asks the host only while someone has the panel open. */
	function load() {
		if (panel.open && online && !app.readOnly) void refresh();
	}
	const showHint = () => {
		// Without a network here, the other machine isn't what's missing.
		hint.hidden = online || !navigator.onLine;
	};

	return {
		open: load,
		/** On every hello, so also when only the display changed. */
		connected() {
			clearTimeout(goneTimer);
			goneSince = 0;
			hint.hidden = true;
			const back = !online;
			online = true;
			if (app.readOnly) {
				generation++;
				section.hidden = true;
			} else if (back) {
				draw();
				load();
			}
		},
		/** On every failed try to connect, too. */
		disconnected() {
			online = false;
			clearTimeout(poll);
			generation++;
			draw();
			if (!goneSince) {
				goneSince = Date.now();
				goneTimer = setTimeout(showHint, GONE);
			} else if (Date.now() - goneSince >= GONE) showHint();
		},
	};
}
