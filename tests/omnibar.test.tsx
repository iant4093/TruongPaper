// @vitest-environment jsdom
// Import link classification and Workshop preview dispatch.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';

const invokeMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));

import { WorkshopImport } from '../src/components/WorkshopImport';
import { WorkshopBrowser } from '../src/components/WorkshopBrowser';
import { PhotosApiView } from '../src/components/views/PhotosApiView';
import { parseImportLink } from '../src/lib/importLinks';
import { useAppStore } from '../src/store/useAppStore';

describe('parseImportLink classification', () => {
  it.each([
    ['https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371', '2841928371'],
    // Round-45 #96: plain http:// workshop links parse EXACTLY like https
    // (the backend authority accepts http:'/'https:' schemes).
    ['http://steamcommunity.com/sharedfiles/filedetails/?id=2841928371', '2841928371'],
    ['http://www.steamcommunity.com/sharedfiles/filedetails/?id=1966389027&searchtext=rain', '1966389027'],
    ['https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371&searchtext=rain', '2841928371'],
    ['https://steamcommunity.com/workshop/filedetails/?id=1100550912', '1100550912'],
    ['steamcommunity.com/sharedfiles/filedetails?l=english&id=1966389027', '1966389027'],
    // Scheme-less host with a `://` later in the QUERY (searchtext=https://):
    // scheme detection must look only at the scheme position — an
    // includes('://') anywhere sent this to `new URL()` as a relative
    // reference, which always threw (round-25 importLinks fix).
    ['steamcommunity.com/sharedfiles/filedetails?id=2841928371&searchtext=https://example.com', '2841928371'],
    ['steamcommunity.com/sharedfiles/filedetails?searchtext=https://example.com&id=1100550912', '1100550912'],
    ['steam://url/CommunityFilePage/2841928371', '2841928371'],
    ['  2841928371  ', '2841928371'],
    ['1234567', '1234567'],
  ])('Steam Workshop: %s', (input, workshopId) => {
    expect(parseImportLink(input)).toEqual({ kind: 'steam_workshop', workshopId });
  });

  it.each([
    ['https://iantruongphotography.com/album/bald-mountain-11-1', 'bald-mountain-11-1'],
    ['https://www.iantruongphotography.com/album/Cape-Horn-11-7/', 'cape-horn-11-7'],
    ['iantruongphotography.com/album/mt-rainier-astro', 'mt-rainier-astro'],
    ['cape-horn-11-7', 'cape-horn-11-7'],
    ['Seattle-Street-Night', 'seattle-street-night'],
  ])('Photo album: %s', (input, albumSlug) => {
    expect(parseImportLink(input)).toEqual({ kind: 'photo_album', albumSlug });
  });

  // Backend `parse_album_slug` parity: bare slugs and any last-`/album/`
  // segment are accepted as album slugs regardless of host/scheme form.
  it.each([
    ['12345', '12345'],
    ['singleword', 'singleword'],
    ['https://example.com/album/foo-bar?x', 'foo-bar'],
    ['steam://open/games', 'games'],
  ])('Photo album (backend slug parity): %s', (input, albumSlug) => {
    expect(parseImportLink(input)).toEqual({ kind: 'photo_album', albumSlug });
  });

  it.each(['', '   ', 'hello world'])(
    'rejects %j',
    (input) => {
      expect(parseImportLink(input)).toBeNull();
    }
  );

  it('round-42 #96: steam:// nesting/depth parity — single openurl wrapper resolves, nested steam:// wrappers are refused by the guard', () => {
    const id = '2841928371';
    // One openurl layer wrapping an https filedetails URL resolves.
    expect(parseImportLink(`steam://openurl/https://steamcommunity.com/sharedfiles/filedetails/?id=${id}`))
      .toEqual({ kind: 'steam_workshop', workshopId: id });
    // One openurl layer wrapping a CommunityFilePage steam:// URL is
    // refused BY THE WORKSHOP PARSER (nested-steam guard: rest starts
    // with steam://) — then the album parser sees the terminal digits
    // segment as a bare slug (the workshop guard only blocks terminal
    // filedetails/communityfilepage segments). Pin the fallthrough so a
    // guard change here is a deliberate decision, not an accident.
    expect(parseImportLink(`steam://openurl/steam://url/CommunityFilePage/${id}`))
      .toEqual({ kind: 'photo_album', albumSlug: id });
    // Double-wrapped openurl (openurl inside openurl) around an https
    // filedetails URL: refused by the same guard, and the terminal
    // filedetails segment trips the workshop-path guard → null outright.
    expect(parseImportLink(`steam://openurl/steam://openurl/https://steamcommunity.com/sharedfiles/filedetails/?id=${id}`)).toBeNull();
    // Plain steam://url/CommunityFilePage (no wrapper) still resolves; an
    // extra trailing segment after the id falls through to the album
    // parser (backend-accepted album form — the segment IS the slug).
    expect(parseImportLink(`steam://url/CommunityFilePage/${id}`)).toEqual({ kind: 'steam_workshop', workshopId: id });
    expect(parseImportLink(`steam://url/CommunityFilePage/${id}/extra`)).toEqual({ kind: 'photo_album', albumSlug: 'extra' });
  });

  it('round-48 #96: steam://openurl PREPROCESSING legs — tab/LF/CR removed ANYWHERE in the wrapped rest, the C0+JS-trim union trims rest edges (NBSP/FEFF/C0), NEL is NOT trimmed; C0-padded nested steam:// still hits the guard', () => {
    const id = '2841928371';
    const wrapped = (rest: string) => `steam://openurl/${rest}`;
    const https = `https://steamcommunity.com/sharedfiles/filedetails/?id=${id}`;
    // Tab/LF/CR inside the rest (scheme, host, and id digits) are
    // removed before the recursive parse — the backend's exact
    // preprocessing, mirrored.
    expect(parseImportLink(wrapped(`ht\ttps://steamcommunity.com/sharedfiles/filedetails/?id=${id}`)))
      .toEqual({ kind: 'steam_workshop', workshopId: id });
    expect(parseImportLink(wrapped('https://steamcommunit\ty.com/sharedfiles/filedetails/?id=' + id)))
      .toEqual({ kind: 'steam_workshop', workshopId: id });
    expect(parseImportLink(wrapped(`https://steamcommunity.com/sharedfiles/filedetails/?id=28419\n2837\r1`)))
      .toEqual({ kind: 'steam_workshop', workshopId: id });
    // Leading tab right after the prefix removed by the same pass.
    expect(parseImportLink(wrapped(`\t${https}`))).toEqual({ kind: 'steam_workshop', workshopId: id });
    // Rest-edge union trim: C0 controls (\u0001), NBSP and FEFF all
    // trim (JS trim set ∪ C0-to-space) — on BOTH edges.
    expect(parseImportLink(wrapped(`\u0001${https}`))).toEqual({ kind: 'steam_workshop', workshopId: id });
    expect(parseImportLink(wrapped(`\u00a0${https}`))).toEqual({ kind: 'steam_workshop', workshopId: id });
    expect(parseImportLink(wrapped(`\ufeff${https}`))).toEqual({ kind: 'steam_workshop', workshopId: id });
    expect(parseImportLink(wrapped(`${https}\u0001`))).toEqual({ kind: 'steam_workshop', workshopId: id });
    expect(parseImportLink(wrapped(`${https}\u00a0`))).toEqual({ kind: 'steam_workshop', workshopId: id });
    // NEL (\u0085) is in NEITHER trim set for the workshop parser:
    // the padded rest never parses as a workshop URL (and the
    // terminal filedetails segment trips the workshop guard → null).
    expect(parseImportLink(wrapped(`\u0085${https}`))).toBeNull();
    // C0-padded NESTED steam:// is still caught by the guard AFTER
    // preprocessing (rest starts with steam:// once trimmed):
    // workshop-refused, terminal digits fall through to an album slug.
    expect(parseImportLink(wrapped(`\u0001steam://url/CommunityFilePage/${id}`)))
      .toEqual({ kind: 'photo_album', albumSlug: id });
    expect(parseImportLink(wrapped(`\u0085steam://url/CommunityFilePage/${id}`)))
      .toEqual({ kind: 'photo_album', albumSlug: id });
  });

  it('round-42 #96: slug shape parity — 256-char cap boundary, hyphen rules, and the literal "album" rejection (incl. /ALBUM/)', () => {
    // Cap: exactly 256 chars accepted, 257 rejected.
    const slug256 = 'a'.repeat(256);
    expect(parseImportLink(slug256)).toEqual({ kind: 'photo_album', albumSlug: slug256 });
    expect(parseImportLink('a'.repeat(257))).toBeNull();
    expect(parseImportLink(`https://iantruongphotography.com/album/${'b'.repeat(256)}`))
      .toEqual({ kind: 'photo_album', albumSlug: 'b'.repeat(256) });
    expect(parseImportLink(`https://iantruongphotography.com/album/${'b'.repeat(257)}`)).toBeNull();
    // Hyphen shape: leading / trailing / consecutive hyphens reject.
    expect(parseImportLink('-abc')).toBeNull();
    expect(parseImportLink('abc-')).toBeNull();
    expect(parseImportLink('a--b')).toBeNull();
    expect(parseImportLink('a-b-c')).toEqual({ kind: 'photo_album', albumSlug: 'a-b-c' });
    // The literal slug "album" rejects (bare, URL-terminal, and the
    // uppercase-marker form whose tail IS the literal).
    expect(parseImportLink('album')).toBeNull();
    expect(parseImportLink('ALBUM')).toBeNull();
    expect(parseImportLink('https://iantruongphotography.com/album/')).toBeNull();
    expect(parseImportLink('/album')).toBeNull();
    // …while an uppercase MARKER with a real slug resolves (ASCII-folded
    // marker search, slug lowercased).
    expect(parseImportLink('https://iantruongphotography.com/ALBUM/Cape-Horn-11-7'))
      .toEqual({ kind: 'photo_album', albumSlug: 'cape-horn-11-7' });
  });

  it('round-47 #96: slug CHARSET boundaries — ſ (U+017F) and ı (U+0131) REJECT (Unicode folds would accept them as s/i), Kelvin K (U+212A) FOLDS to k and accepts, underscore/dot reject', () => {
    // ſ: a case-insensitive [a-z] regex (or full case-fold) maps ſ→s and
    // would ACCEPT — the backend ASCII check rejects it after
    // toLowerCase leaves it non-ASCII. Bare and URL forms both reject.
    expect(parseImportLink('\u017Flam-47')).toBeNull();
    expect(parseImportLink('https://iantruongphotography.com/album/\u017Flam-47')).toBeNull();
    // ı (dotless i): Unicode uppercase/fold would make it 'i' — reject.
    expect(parseImportLink('\u0131slak-47')).toBeNull();
    expect(parseImportLink('https://iantruongphotography.com/album/\u0131slak-47')).toBeNull();
    // Kelvin sign U+212A lowercases to ASCII 'k' in BOTH JS and Rust
    // Unicode lowercase — accepted as the folded slug (pinned literal).
    expect(parseImportLink('\u212Aelvin-47')).toEqual({ kind: 'photo_album', albumSlug: 'kelvin-47' });
    expect(parseImportLink('https://iantruongphotography.com/album/\u212Aelvin-47'))
      .toEqual({ kind: 'photo_album', albumSlug: 'kelvin-47' });
    // Underscore and dot are outside [a-z0-9-] — reject (bare + URL).
    expect(parseImportLink('under_score-47')).toBeNull();
    expect(parseImportLink('dot.slug-47')).toBeNull();
    expect(parseImportLink('https://iantruongphotography.com/album/under_score-47')).toBeNull();
    expect(parseImportLink('https://iantruongphotography.com/album/dot.slug-47')).toBeNull();
  });

  it('round-47 #96: http(s) /workshop/filedetails links — valid id resolves steam_workshop (hosted + scheme-less); failed/missing id returns null, NEVER a bogus "filedetails" album slug', () => {
    const id = '2841928371';
    expect(parseImportLink(`https://steamcommunity.com/workshop/filedetails/?id=${id}`))
      .toEqual({ kind: 'steam_workshop', workshopId: id });
    expect(parseImportLink(`http://www.steamcommunity.com/workshop/filedetails/?id=${id}`))
      .toEqual({ kind: 'steam_workshop', workshopId: id });
    expect(parseImportLink(`steamcommunity.com/workshop/filedetails/?id=${id}`))
      .toEqual({ kind: 'steam_workshop', workshopId: id });
    // Failed id: the terminal-segment guard must null the WHOLE link —
    // falling through to the album parser would mint slug 'filedetails'.
    expect(parseImportLink('https://steamcommunity.com/workshop/filedetails/?id=abc')).toBeNull();
    expect(parseImportLink('https://steamcommunity.com/workshop/filedetails/?id=123')).toBeNull();
    expect(parseImportLink('https://steamcommunity.com/workshop/filedetails/')).toBeNull();
    expect(parseImportLink('https://steamcommunity.com/workshop/filedetails')).toBeNull();
  });
});

/** A realistic DataTransfer shape, as a browser delivers one: getData
 *  PLUS types/files and an items list exposing BOTH index access and the
 *  DataTransferItemList.item() API (a handler using either must see the
 *  same event). One helper so every stub in this file is shaped alike. */
function realisticClipboardData(text: string) {
  const item = {
    kind: 'string', type: 'text/plain',
    getAsString: (cb: (s: string) => void) => cb(text),
    // A text item carries no file: getAsFile() is null (a file paste would
    // carry a real File here instead).
    getAsFile: () => null,
  };
  const items = [item] as typeof item[] & { item: (index: number) => typeof item | null };
  items.item = (index: number) => items[index] ?? null;
  // FileList shape: index access PLUS .item(i) (null out of range), like
  // DataTransferItemList.item() above — handlers using either API must
  // see the same (empty, for a text paste) file list.
  const files = [] as unknown as unknown[] & { item: (index: number) => unknown };
  files.item = (index: number) => files[index] ?? null;
  return {
    // Browser getData(format) semantics: only AVAILABLE formats return the
    // text ('text/plain', plus the legacy 'text' alias — format matching is
    // ASCII case-insensitive); any unavailable format returns ''.
    getData: (format?: string) => {
      const normalized = (format ?? '').toLowerCase();
      return normalized === 'text/plain' || normalized === 'text' ? text : '';
    },
    setData: () => {},
    types: ['text/plain'],
    files,
    items,
  };
}

describe('realisticClipboardData shape', () => {
  it('exposes FileList.item() and DataTransferItem.getAsFile()/item() like a browser DataTransfer', () => {
    const data = realisticClipboardData('hello');
    expect(data.getData('text/plain')).toBe('hello');
    // Unavailable formats return '' (a browser never invents HTML/JSON data
    // for a plain-text paste); the 'text' alias and case variants resolve.
    expect(data.getData('text/html')).toBe('');
    expect(data.getData('application/json')).toBe('');
    expect(data.getData('')).toBe('');
    expect(data.getData('text')).toBe('hello');
    expect(data.getData('TEXT/PLAIN')).toBe('hello');
    expect(data.types).toEqual(['text/plain']);
    // FileList: empty for a text paste, via BOTH access forms.
    expect(data.files).toHaveLength(0);
    expect(data.files.item(0)).toBeNull();
    expect((data.files as unknown[])[0]).toBeUndefined();
    // ItemList: index access and .item() agree; a string item has no file.
    expect(data.items[0].getAsFile()).toBeNull();
    expect(data.items.item(0)?.getAsFile()).toBeNull();
    expect(data.items.item(1)).toBeNull();
    let viaItem = '';
    data.items.item(0)!.getAsString((s) => { viaItem = s; });
    expect(viaItem).toBe('hello');
  });
});

/** A real paste event, plus the insertion jsdom cannot perform itself:
 *  the browser inserts the pasted text AT THE CARET (replacing any
 *  selection, truncated to the field's maxLength so the RESULT fits),
 *  moves the caret past the inserted text, sets the value via the native
 *  setter (so React's value tracking sees it) and fires `input`, which
 *  is what the controlled inputs' onChange listens to. Returns after
 *  the value lands. (Replacing the whole value wholesale — the old
 *  helper shape — modeled no real paste into a non-empty field.) */
async function pasteInto(input: HTMLInputElement, text: string) {
  const notPrevented = fireEvent.paste(input, { clipboardData: realisticClipboardData(text) });
  // A paste handler that prevented the default (or a disabled/readOnly
  // field, which a real user paste could not insert into) means no
  // insertion happens.
  if (!notPrevented || input.disabled || input.readOnly) return;
  let start = input.value.length;
  let end = input.value.length;
  try {
    if (input.selectionStart !== null) start = input.selectionStart;
    if (input.selectionEnd !== null) end = input.selectionEnd;
  } catch { /* no selection API: append at the end */ }
  let inserted = text;
  if (input.maxLength > 0) {
    const room = input.maxLength - (input.value.length - (end - start));
    inserted = text.slice(0, Math.max(0, room));
  }
  const merged = input.value.slice(0, start) + inserted + input.value.slice(end);
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!;
  setter.call(input, merged);
  try { input.setSelectionRange(start + inserted.length, start + inserted.length); } catch { /* best effort */ }
  fireEvent.input(input);
  await vi.waitFor(() => expect(input.value).toBe(merged));
}

describe('<WorkshopImport />', () => {
  const initial = useAppStore.getState();
  beforeEach(() => {
    invokeMock.mockReset();
    localStorage.clear();
    useAppStore.setState(initial, true);
    invokeMock.mockResolvedValue(null);
  });
  afterEach(cleanup);

  it('is only the import menu: no link field, no second search box', () => {
    render(<WorkshopImport />);
    expect(screen.getByRole('button', { name: /Import from computer/ })).toBeTruthy();
    // BOTH text-entry roles counted: a search-type field has role
    // searchbox (not textbox), so querying only 'textbox' would miss a
    // second search box declared as type="search".
    expect(screen.queryAllByRole('textbox')).toHaveLength(0);
    expect(screen.queryAllByRole('searchbox')).toHaveLength(0);
    expect(screen.queryByRole('textbox')).toBeNull();
    expect(screen.queryByRole('searchbox')).toBeNull();
    // With the menu OPEN, recount with hidden fields INCLUDED — a field
    // hidden inside the closed popover (or an aria-hidden slot) must not
    // slip past the first count: hidden:true queries plus a raw DOM sweep
    // for input/textarea/contenteditable (password fields have no textbox
    // role at all, so only the DOM sweep can see them).
    fireEvent.click(screen.getByRole('button', { name: /Import from computer/ }));
    expect(screen.getAllByRole('menuitem').length).toBeGreaterThan(0);
    expect(screen.queryAllByRole('textbox', { hidden: true })).toHaveLength(0);
    expect(screen.queryAllByRole('searchbox', { hidden: true })).toHaveLength(0);
    expect(document.querySelectorAll('input, textarea, [contenteditable]:not([contenteditable="false"])')).toHaveLength(0);
  });

  it('ignores pasted Workshop links and never opens the sign-in sheet on its own', async () => {
    render(<WorkshopImport />);
    const evt = new Event('paste', { bubbles: true, cancelable: true }) as Event & { clipboardData: unknown };
    // A realistic DataTransfer shape: types/files/items alongside getData
    // (a handler reading .types/.items must see the same event a browser
    // would deliver, not a getData-only stub).
    evt.clipboardData = realisticClipboardData('steam://url/CommunityFilePage/2841928371');
    await act(async () => { window.dispatchEvent(evt); });
    expect(evt.defaultPrevented).toBe(false);
    expect(invokeMock).not.toHaveBeenCalled();
    expect(useAppStore.getState().authModalOpen).toBe(false);
  });

  it('a paste dispatched on document.body traverses document listeners yet triggers no inspect (document-listener pin)', async () => {
    // The window-dispatched paste above cannot reach a DOCUMENT-level
    // listener (its path never descends through document), so it cannot
    // prove the absence of a global paste handler. Dispatching on
    // document.body with bubbles:true traverses body → … → document →
    // window — exactly the path a document paste listener would see.
    render(<WorkshopImport />);
    const seen: string[] = [];
    const spy = () => { seen.push('document-saw-paste'); };
    document.addEventListener('paste', spy);
    try {
      const evt = new Event('paste', { bubbles: true, cancelable: true }) as Event & { clipboardData: unknown };
      evt.clipboardData = realisticClipboardData('steam://url/CommunityFilePage/2841928371');
      await act(async () => { document.body.dispatchEvent(evt); });
      // Non-vacuous traversal: our own document listener DID see the event…
      expect(seen).toEqual(['document-saw-paste']);
      // …yet no app handler intercepted it: not prevented, no inspect
      // invoke, no sign-in sheet (there is no global paste handler).
      expect(evt.defaultPrevented).toBe(false);
      expect(invokeMock).not.toHaveBeenCalled();
      expect(useAppStore.getState().authModalOpen).toBe(false);
    } finally {
      document.removeEventListener('paste', spy);
    }
  });

  it('a paste dispatched on the WorkshopImport trigger subtree itself triggers no inspect', async () => {
    // The button/descendant twin of the window/body dispatches above: a
    // real paste targeted at the import trigger (or its icon/label
    // descendant) bubbles button → … → document → window. WorkshopImport
    // must not intercept it (no global/subtree paste handler), exactly as
    // with the other targets.
    render(<WorkshopImport />);
    const trigger = screen.getByRole('button', { name: /Import from computer/ });
    const descendant = trigger.querySelector('svg') ?? trigger.firstElementChild;
    expect(descendant, 'trigger should render a descendant element').toBeTruthy();
    // Realistic clipboardData: getData PLUS types/files/items, so a handler
    // branching on DataTransferItem/File presence sees a browser-shaped
    // event (a getData-only stub could hide such a branch).
    const makePaste = () => {
      const evt = new Event('paste', { bubbles: true, cancelable: true }) as Event & { clipboardData: unknown };
      evt.clipboardData = realisticClipboardData('steam://url/CommunityFilePage/2841928371');
      return evt;
    };
    const seen: string[] = [];
    const spy = () => { seen.push('document-saw-paste'); };
    document.addEventListener('paste', spy);
    try {
      const evt = makePaste();
      await act(async () => { descendant!.dispatchEvent(evt); });
      // Non-vacuous: the event really traversed the subtree to document…
      expect(seen).toEqual(['document-saw-paste']);
      // …yet nothing intercepted it on the way.
      expect(evt.defaultPrevented).toBe(false);
      expect(invokeMock).not.toHaveBeenCalled();
      expect(useAppStore.getState().authModalOpen).toBe(false);
      expect(screen.queryByRole('menu')).toBeNull();
      // Paste ON THE TRIGGER ITSELF, focused: a choosing-gated or
      // subtree-scoped handler would be most likely to fire exactly here.
      trigger.focus();
      expect(document.activeElement).toBe(trigger);
      const focusedEvt = makePaste();
      await act(async () => { trigger.dispatchEvent(focusedEvt); });
      expect(seen).toHaveLength(2);
      expect(focusedEvt.defaultPrevented).toBe(false);
      expect(invokeMock).not.toHaveBeenCalled();
      expect(useAppStore.getState().authModalOpen).toBe(false);
      expect(document.activeElement).toBe(trigger);
      // Paste with the menu OPEN: LocalImport's document listeners are
      // choosing-gated, so an open-menu paste is the remaining shape a
      // global handler could hide behind — still no interception, and the
      // open menu is undisturbed (paste is not one of its dismiss acts).
      await act(async () => { fireEvent.click(trigger); });
      expect(screen.getByRole('menu')).toBeTruthy();
      const openEvt = makePaste();
      await act(async () => { descendant!.dispatchEvent(openEvt); });
      expect(seen).toHaveLength(3);
      expect(openEvt.defaultPrevented).toBe(false);
      expect(invokeMock).not.toHaveBeenCalled();
      expect(useAppStore.getState().authModalOpen).toBe(false);
      expect(screen.getByRole('menu')).toBeTruthy();
      // Paste with the menu OPEN on the FOCUSED popover/menuitem itself:
      // the choosing effect auto-focuses the first menuitem, making it
      // the focused target — a choosing-gated handler scoped to the
      // popover would fire exactly here. Still no interception, and the
      // open menu is undisturbed.
      const popover = screen.getByRole('menu');
      const firstItem = screen.getAllByRole('menuitem')[0];
      firstItem.focus();
      expect(document.activeElement).toBe(firstItem);
      for (const target of [firstItem, popover]) {
        const focusedEvt = makePaste();
        await act(async () => { target.dispatchEvent(focusedEvt); });
        expect(focusedEvt.defaultPrevented).toBe(false);
        expect(invokeMock).not.toHaveBeenCalled();
        expect(useAppStore.getState().authModalOpen).toBe(false);
        expect(screen.getByRole('menu')).toBeTruthy();
        expect(document.activeElement).toBe(firstItem);
      }
      expect(seen).toHaveLength(5);
    } finally {
      document.removeEventListener('paste', spy);
    }
  });

  // Round-23 #98: try/finally cleanup — a failed assertion must not
  // leak the stray input into later tests' document queries.
  it('pasteInto does not insert into a disabled input', async () => {
    const input = document.createElement('input');
    input.disabled = true;
    document.body.appendChild(input);
    try {
      await pasteInto(input, 'hello');
      expect(input.value).toBe('');
    } finally {
      input.remove();
    }
  });

  it('pasteInto does not insert into a readOnly input', async () => {
    const input = document.createElement('input');
    input.readOnly = true;
    document.body.appendChild(input);
    try {
      await pasteInto(input, 'hello');
      expect(input.value).toBe('');
    } finally {
      input.remove();
    }
  });

  it('pasteInto does not insert when a paste handler prevents the default', async () => {
    const input = document.createElement('input');
    document.body.appendChild(input);
    try {
      input.addEventListener('paste', (event) => event.preventDefault());
      await pasteInto(input, 'hello');
      expect(input.value).toBe('');
    } finally {
      input.remove();
    }
  });

  it('pasteInto caret-append: pasting into a NON-EMPTY field inserts at the caret (append at end, mid-string splice, selection replace)', async () => {
    const input = document.createElement('input');
    document.body.appendChild(input);
    try {
      input.value = 'mount';
      input.focus();
      input.setSelectionRange(5, 5); // caret at end
      await pasteInto(input, 'ain');
      expect(input.value).toBe('mountain');
      expect(input.selectionStart).toBe(8);
      // Mid-string caret: insertion splices, existing text survives.
      input.setSelectionRange(2, 2);
      await pasteInto(input, 'XX');
      expect(input.value).toBe('moXXuntain');
      expect(input.selectionStart).toBe(4);
      // A selection is REPLACED by the paste, like a real browser.
      input.setSelectionRange(0, 2);
      await pasteInto(input, 'MO');
      expect(input.value).toBe('MOXXuntain');
    } finally {
      input.remove();
    }
  });

  it('pasteInto truncates to maxLength200 like a browser (Discover search box): only the fitting prefix lands', async () => {
    // The WorkshopBrowser search input carries maxLength={200}: a real
    // paste longer than the room left is truncated by the browser to
    // fit — the helper must land exactly that, not the full text and
    // not a wholesale replace.
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === 'steam_browse_workshop'
        ? { items: [], page: 1, totalPages: 1, totalItems: 0, tagGroups: [] }
        : null);
    render(<WorkshopBrowser />);
    const input = await screen.findByRole('searchbox', { name: 'Search Steam Workshop' }) as HTMLInputElement;
    expect(input.maxLength).toBe(200);
    const long = 'q'.repeat(250);
    await pasteInto(input, long);
    expect(input.value).toBe('q'.repeat(200));
    expect(input.value).toHaveLength(200);
    // With existing content, only the remaining room is filled:
    // 'ab' + 198 pasted chars = 200 total, tail still starts the paste.
    fireEvent.change(input, { target: { value: 'ab' } });
    input.focus();
    input.setSelectionRange(2, 2);
    await pasteInto(input, long);
    expect(input.value).toBe(`ab${'q'.repeat(198)}`);
    expect(input.value).toHaveLength(200);
  });

  it('dispatches one paste to the focused element; WorkshopImport beside it triggers no inspect', async () => {
    const item = { workshopId: '2841928371', title: 'Neon Rain City' };
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === 'steam_browse_workshop'
        ? { items: [], page: 1, totalPages: 1, totalItems: 0, tagGroups: [] }
        : cmd === 'steam_inspect_url'
          ? item
          : cmd === 'steam_guest_availability'
            ? {}
            : null);
    render(<><WorkshopImport /><WorkshopBrowser /></>);
    const input = await screen.findByRole('searchbox', { name: 'Search Steam Workshop' });
    input.focus();
    expect(document.activeElement).toBe(input);
    const pasted = 'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371';
    await pasteInto(input as HTMLInputElement, pasted);
    // Handled once, by the focused input: the value landed exactly once and
    // no sibling/document handler inspected or opened sign-in from the paste.
    expect((input as HTMLInputElement).value).toBe(pasted);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url')).toHaveLength(0);
    expect(useAppStore.getState().authModalOpen).toBe(false);
    await act(async () => { fireEvent.submit(input.closest('form')!); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url'))
      .toEqual([['steam_inspect_url', { urlOrId: '2841928371' }]]);
  });

  it('dispatches a pasted Workshop link submitted in Discover to the preview', async () => {
    const item = { workshopId: '2841928371', title: 'Neon Rain City' };
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === 'steam_browse_workshop'
        ? { items: [], page: 1, totalPages: 1, totalItems: 0, tagGroups: [] }
        : cmd === 'steam_inspect_url'
          ? item
          : cmd === 'steam_guest_availability'
            ? {}
            : null);
    render(<WorkshopBrowser />);
    const input = await screen.findByRole('searchbox', { name: 'Search Steam Workshop' });
    const pasted = 'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371';
    await pasteInto(input as HTMLInputElement, pasted);
    await act(async () => { fireEvent.submit(input.closest('form')!); });
    expect(invokeMock).toHaveBeenCalledWith('steam_inspect_url', { urlOrId: '2841928371' });
    expect(useAppStore.getState().inspectedWorkshop).toMatchObject({ workshopId: '2841928371' });
    expect(useAppStore.getState().authModalOpen).toBe(false);
  });

  it('dispatches a pasted album link submitted in Photography to addAlbum', async () => {
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === 'photo_add_album'
        ? { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: 'https://iantruongphotography.com/album/cape-horn-11-7', isEnabled: true, addedAt: 1 }
        : cmd === 'photo_list_albums'
          ? []
          : null);
    render(<PhotosApiView />);
    const input = screen.getByRole('textbox', { name: 'Ian Truong Photography album link or slug' });
    const pasted = 'https://iantruongphotography.com/album/cape-horn-11-7';
    await pasteInto(input as HTMLInputElement, pasted);
    // INTERMEDIATE pin: the paste itself must NOT have submitted anything —
    // photo_add_album fires only on the explicit submit below (a
    // paste-triggered submit/add would pass the final assertions while
    // double-adding on a real paste+submit).
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'photo_add_album')).toHaveLength(0);
    await act(async () => { fireEvent.submit(input.closest('form')!); });
    expect(invokeMock).toHaveBeenCalledWith('photo_add_album', { urlOrSlug: 'cape-horn-11-7', displayName: undefined });
    expect(useAppStore.getState().savedAlbums.map((a) => a.albumSlug)).toEqual(['cape-horn-11-7']);
    expect((input as HTMLInputElement).value).toBe('');
  });

  it('kind-gate NEGATIVE (Photography): a Workshop link in the album field is rejected — NO photo_add_album, guidance shown', async () => {
    // submitAlbum gates on parsed.kind === 'photo_album': a steam_workshop
    // parse must refuse BEFORE any addAlbum invoke (a kind-blind submit
    // would call photo_add_album with the workshop URL/slug).
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === 'photo_list_albums' ? [] : cmd === 'photo_add_album'
        ? { albumSlug: 'should-not-happen', displayName: 'Nope', albumUrl: '', isEnabled: true, addedAt: 1 }
        : null);
    render(<PhotosApiView />);
    const input = screen.getByRole('textbox', { name: 'Ian Truong Photography album link or slug' });
    const pasted = 'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371';
    await pasteInto(input as HTMLInputElement, pasted);
    invokeMock.mockClear();
    await act(async () => { fireEvent.submit(input.closest('form')!); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'photo_add_album')).toHaveLength(0);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url')).toHaveLength(0);
    expect(screen.getByText('Enter an iantruongphotography.com album URL or slug')).toBeTruthy();
    expect(useAppStore.getState().savedAlbums).toEqual([]);
  });

  it('kind-gate NEGATIVE (Discover): an album link in the Workshop search is a SEARCH, not a preview (no steam_inspect_url)', async () => {
    // WorkshopBrowser's submit previews ONLY steam_workshop parses; a
    // photo_album link falls through to a normal browse search carrying
    // the pasted text verbatim.
    const albumUrl = 'https://iantruongphotography.com/album/cape-horn-11-7';
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === 'steam_browse_workshop'
        ? { items: [], page: 1, totalPages: 1, totalItems: 0, tagGroups: [] }
        : null);
    render(<WorkshopBrowser />);
    const input = await screen.findByRole('searchbox', { name: 'Search Steam Workshop' });
    const pasted = albumUrl;
    await pasteInto(input as HTMLInputElement, pasted);
    invokeMock.mockClear();
    await act(async () => { fireEvent.submit(input.closest('form')!); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url')).toHaveLength(0);
    expect(invokeMock).toHaveBeenCalledWith('steam_browse_workshop', {
      query: { search: albumUrl, sort: 'trending', page: 1, days: 7, tags: [] },
    });
    expect(useAppStore.getState().inspectedWorkshop).toBeNull();
  });

  it('round-49 #96: null-parse SUBMIT legs — garbage that parses to null ("hello world"): Discover treats it as a SEARCH (browse invoke, no inspect, no preview); Photography refuses inline (guidance shown, no photo_add_album, input retained)', async () => {
    // Discover leg: parseImportLink('hello world') === null, so the
    // submit must fall through to update({search}) — never preview().
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === 'steam_browse_workshop'
        ? { items: [], page: 1, totalPages: 1, totalItems: 0, tagGroups: [] }
        : null);
    const discover = render(<WorkshopBrowser />);
    const searchInput = await screen.findByRole('searchbox', { name: 'Search Steam Workshop' });
    fireEvent.change(searchInput, { target: { value: 'hello world' } });
    invokeMock.mockClear();
    await act(async () => { fireEvent.submit(searchInput.closest('form')!); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url')).toHaveLength(0);
    expect(invokeMock).toHaveBeenCalledWith('steam_browse_workshop', {
      query: { search: 'hello world', sort: 'trending', page: 1, days: 7, tags: [] },
    });
    expect(useAppStore.getState().inspectedWorkshop).toBeNull();
    discover.unmount();
    // Photography leg: the same null parse refuses BEFORE addAlbum with
    // the guidance message; the typed text stays for correction.
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === 'photo_list_albums' ? [] : cmd === 'photo_add_album'
        ? { albumSlug: 'should-not-happen49', displayName: 'Nope', albumUrl: '', isEnabled: true, addedAt: 1 }
        : null);
    render(<PhotosApiView />);
    const albumInput = screen.getByRole('textbox', { name: 'Ian Truong Photography album link or slug' });
    fireEvent.change(albumInput, { target: { value: 'hello world' } });
    invokeMock.mockClear();
    await act(async () => { fireEvent.submit(albumInput.closest('form')!); });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'photo_add_album')).toHaveLength(0);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'steam_inspect_url')).toHaveLength(0);
    expect(screen.getByText('Enter an iantruongphotography.com album URL or slug')).toBeTruthy();
    expect((albumInput as HTMLInputElement).value).toBe('hello world');
    expect(useAppStore.getState().savedAlbums).toEqual([]);
  });

  it('round-42 #96: addAlbum REJECTION in Photography — backend error surfaces as the album message, savedAlbums unchanged, typed slug retained', async () => {
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === 'photo_list_albums' ? [] : cmd === 'photo_add_album'
        ? (() => { throw new Error('album not found42'); })()
        : null);
    render(<PhotosApiView />);
    const input = screen.getByRole('textbox', { name: 'Ian Truong Photography album link or slug' });
    await pasteInto(input as HTMLInputElement, 'missing-album-42');
    await act(async () => { fireEvent.submit(input.closest('form')!); });
    // The invoke carried the parsed slug; its rejection lands inline.
    expect(invokeMock).toHaveBeenCalledWith('photo_add_album', { urlOrSlug: 'missing-album-42', displayName: undefined });
    await screen.findByText('album not found42');
    expect(useAppStore.getState().savedAlbums).toEqual([]);
    // Input retained for a corrected retry (clear runs only on success).
    expect((input as HTMLInputElement).value).toBe('missing-album-42');
  });
});

it('round-50 #96: Workshop id 6/12-digit BOUNDARIES — bare ids at exactly 6 and 12 significant digits parse as steam_workshop (zero-padding stripped), 5 and 13 significant digits fall through to album slugs; the same boundaries inside ?id= URLs (bad lengths guard-null, never album fallthrough)', () => {
  const steam = (workshopId: string) => ({ kind: 'steam_workshop', workshopId });
  const album = (albumSlug: string) => ({ kind: 'photo_album', albumSlug });
  // Bare ids: significance is counted AFTER stripping leading zeros.
  expect(parseImportLink('123456')).toEqual(steam('123456'));
  expect(parseImportLink('123456789012')).toEqual(steam('123456789012'));
  expect(parseImportLink('0000123456')).toEqual(steam('123456'));
  expect(parseImportLink('000123456789012')).toEqual(steam('123456789012'));
  expect(parseImportLink('12345')).toEqual(album('12345'));
  expect(parseImportLink('1234567890123')).toEqual(album('1234567890123'));
  expect(parseImportLink('0000012345')).toEqual(album('0000012345'));
  expect(parseImportLink('0001234567890123')).toEqual(album('0001234567890123'));
  // ?id= boundaries in a workshop URL.
  const url = (id: string) => `https://steamcommunity.com/sharedfiles/filedetails/?id=${id}`;
  expect(parseImportLink(url('123456'))).toEqual(steam('123456'));
  expect(parseImportLink(url('123456789012'))).toEqual(steam('123456789012'));
  expect(parseImportLink(url('000123456'))).toEqual(steam('123456'));
  expect(parseImportLink(url('12345'))).toBeNull();
  expect(parseImportLink(url('1234567890123'))).toBeNull();
  expect(parseImportLink(url('000012345'))).toBeNull();
});

it('round-51 #96: INTERIOR C0 rejection — C0 controls INSIDE a slug/id/host reject everywhere (only the tab/LF/CR-removal and edge-trim positions are forgiven); leading-C0 and tab-interior controls in a workshop URL stay accepted as the contrast', () => {
  const steam = (workshopId: string) => ({ kind: 'steam_workshop', workshopId });
  // Interior C0 in a bare slug: not in the slug charset → null (never a
  // partially-cleaned slug).
  expect(parseImportLink('cape-\u0001horn-11-7')).toBeNull();
  expect(parseImportLink('cape-\u001fhorn-11-7')).toBeNull();
  expect(parseImportLink('cape-\u000bhorn-11-7')).toBeNull(); // VT interior
  expect(parseImportLink('cape-\u000chorn-11-7')).toBeNull(); // FF interior
  expect(parseImportLink('cape-\u00a0horn-11-7')).toBeNull(); // NBSP interior
  // Interior C0 in an album URL slug segment.
  expect(parseImportLink('https://iantruongphotography.com/album/cape-\u0007horn-11-7')).toBeNull();
  expect(parseImportLink('https://iantruongphotography.com/album/cape-\u0000horn')).toBeNull();
  // Interior C0 in a bare workshop id.
  expect(parseImportLink('28419\u000128371')).toBeNull();
  expect(parseImportLink('28419\u00028371')).toBeNull();
  // Interior C0 in a workshop URL id (survives URL parsing percent-encoded
  // in the query — the digit check must still reject it).
  const url = (id: string) => `https://steamcommunity.com/sharedfiles/filedetails/?id=${id}`;
  expect(parseImportLink(url('28419\u000128371'))).toBeNull();
  expect(parseImportLink(url('28419\u001f28371'))).toBeNull();
  // Interior C0 in a steam:// CommunityFilePage id segment.
  expect(parseImportLink('steam://url/CommunityFilePage/28419\u00028371')).toBeNull();
  // Interior C0 in the host part.
  expect(parseImportLink('https://steamcommunit\u0001y.com/sharedfiles/filedetails/?id=2841928371')).toBeNull();
  // Contrasts that stay ACCEPTED: tab/LF/CR removed anywhere by the URL
  // parser, and leading C0 trimmed at the edges.
  expect(parseImportLink(url('28419\t28371'))).toEqual(steam('2841928371'));
  expect(parseImportLink('\u0001https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371')).toEqual(steam('2841928371'));
  expect(parseImportLink('cape-horn-11-7')).toEqual({ kind: 'photo_album', albumSlug: 'cape-horn-11-7' });
});

it('round-52 #96: percent-decoded + NEL marker guard — percent-encoded or NEL-padded sharedfiles/filedetails markers on a failed-workshop URL guard-null (never a bogus filedetails album); a NEL-padded real album still parses', () => {
  const url = (path: string) => `https://steamcommunity.com/${path}?id=abc`;
  expect(parseImportLink(url('%73haredfiles/filedetails/'))).toBeNull();
  expect(parseImportLink(url('sharedfiles/filedetails\u0085/'))).toBeNull();
  expect(parseImportLink(url('sharedfiles\u0085/filedetails/'))).toBeNull();
  expect(parseImportLink(url('sharedfiles/%20filedetails'))).toBeNull();
  expect(parseImportLink(url('%77orkshop/filedetails/'))).toBeNull();
  // Contrast: a markerless album URL with a trailing NEL still resolves
  // (the album parser Rust-trims the slug tail).
  expect(parseImportLink('https://iantruongphotography.com/album/cape-horn-11-7\u0085'))
    .toEqual({ kind: 'photo_album', albumSlug: 'cape-horn-11-7' });
});

it('round-52 #96: TRAILING-SEGMENT tolerance — an extra segment after filedetails falls through to the album parser (valid slug tail), a valid id after the extra segment still parses as workshop, and album extra segments still reject', () => {
  const steam = (workshopId: string) => ({ kind: 'steam_workshop' as const, workshopId });
  // Trailing id segment: workshop parser needs ?id= (none) → guard's
  // terminal segment is the digits (not a marker) → album fallthrough.
  expect(parseImportLink('https://steamcommunity.com/sharedfiles/filedetails/2841928371'))
    .toEqual({ kind: 'photo_album', albumSlug: '2841928371' });
  expect(parseImportLink('https://steamcommunity.com/sharedfiles/filedetails/extra-slug52'))
    .toEqual({ kind: 'photo_album', albumSlug: 'extra-slug52' });
  // Extra segment BEFORE a valid ?id=: the workshop parser accepts the
  // '/filedetails/' prefix form with a trailing segment.
  expect(parseImportLink('https://steamcommunity.com/sharedfiles/filedetails/extra?id=2841928371'))
    .toEqual(steam('2841928371'));
  // steam:// CommunityFilePage with a trailing segment: workshop rejects
  // (non-empty slice[2]), terminal segment is not a marker → album tail.
  expect(parseImportLink('steam://url/CommunityFilePage/2841928371/extra52'))
    .toEqual({ kind: 'photo_album', albumSlug: 'extra52' });
  // Trailing slashes never shield the terminal marker from the guard.
  expect(parseImportLink('https://steamcommunity.com/sharedfiles/filedetails//?id=abc')).toBeNull();
  // Contrast: a REAL album URL with an extra segment still rejects.
  expect(parseImportLink('https://iantruongphotography.com/album/cape-horn-11-7/extra')).toBeNull();
});

it('round-56 #96: prefix-BOUNDARY + CASE legs — scheme-less host prefixes require the slash boundary (evil-suffix hosts never resolve as workshop, and the terminal filedetails guard nulls them outright); path prefixes require a segment boundary (filedetailsXYZ falls through to the album tail); scheme/host/path/marker casing is fully case-insensitive on every spelling (https, scheme-less, steam://url, steam://openurl)', () => {
  const id = '2841928371';
  const steam = (workshopId: string) => ({ kind: 'steam_workshop' as const, workshopId });
  // Host prefix boundary: `steamcommunity.com.evil.com` / `notsteamcommunity.com`
  // are NOT steam hosts — the workshop parse refuses, and the sharedfiles
  // guard (terminal filedetails) keeps the terminal segment out of the
  // album parser (null outright, never a bogus 'filedetails' slug).
  expect(parseImportLink(`https://steamcommunity.com.evil.com/sharedfiles/filedetails/?id=${id}`)).toBeNull();
  expect(parseImportLink(`https://notsteamcommunity.com/sharedfiles/filedetails/?id=${id}`)).toBeNull();
  expect(parseImportLink(`steamcommunity.com.evil.com/sharedfiles/filedetails/?id=${id}`)).toBeNull();
  expect(parseImportLink(`https://www.steamcommunity.com.evil.com/sharedfiles/filedetails/?id=${id}`)).toBeNull();
  // Path prefix boundary: `filedetailsXYZ` is not the filedetails page —
  // the workshop parse refuses (no boundary), the guard's terminal segment
  // is 'filedetailsxyz' (not a marker), so the album parser takes the tail
  // segment as a bare slug (backend-parity fallthrough, pinned).
  expect(parseImportLink(`https://steamcommunity.com/sharedfiles/filedetailsXYZ?id=${id}`))
    .toEqual({ kind: 'photo_album', albumSlug: 'filedetailsxyz' });
  // Prefix-twisted MARKER segments (`sharedfilesx`, `workshopx`) are not
  // workshop markers either — neither the parser nor the guard engages,
  // so the album parser's last-segment tail ('filedetails') lands as a
  // bare slug (backend parse_album_slug parity; the guard only fires on
  // the exact marker spellings).
  expect(parseImportLink(`https://steamcommunity.com/sharedfilesx/filedetails/?id=${id}`))
    .toEqual({ kind: 'photo_album', albumSlug: 'filedetails' });
  expect(parseImportLink(`https://steamcommunity.com/workshopx/filedetails/?id=${id}`))
    .toEqual({ kind: 'photo_album', albumSlug: 'filedetails' });
  // Case-insensitivity on every spelling:
  // https with shouting scheme/host/path.
  expect(parseImportLink(`HTTPS://STEAMCOMMUNITY.COM/SHAREDFILES/FILEDETAILS/?id=${id}`)).toEqual(steam(id));
  expect(parseImportLink(`HtTpS://Www.StEaMcOmMuNiTy.CoM/WoRkShOp/FiLeDeTaIlS/?id=${id}`)).toEqual(steam(id));
  // Scheme-less shouting host.
  expect(parseImportLink(`STEAMCOMMUNITY.COM/sharedfiles/filedetails/?id=${id}`)).toEqual(steam(id));
  expect(parseImportLink(`WWW.STEAMCOMMUNITY.COM/workshop/filedetails/?id=${id}`)).toEqual(steam(id));
  // steam:// host + page casing.
  expect(parseImportLink(`STEAM://URL/COMMUNITYFILEPAGE/${id}`)).toEqual(steam(id));
  expect(parseImportLink(`steam://openurl/HTTPS://STEAMCOMMUNITY.COM/SHAREDFILES/FILEDETAILS/?id=${id}`)).toEqual(steam(id));
  // The guard's marker comparison is case-insensitive too: a shouting
  // failed-workshop URL (bad id) still guards null instead of falling
  // through to a 'FILEDETAILS' album slug.
  expect(parseImportLink('https://STEAMCOMMUNITY.COM/SHAREDFILES/FILEDETAILS/?id=abc')).toBeNull();
  // Album marker case boundary: '/ALBUM/' is the marker (ASCII-folded
  // search), '/albumx/' is not — the tail segment still parses as a bare
  // slug because parseAlbumSlug takes the last segment when no marker hits.
  expect(parseImportLink('https://iantruongphotography.com/ALBUM/Cape-Horn-11-7'))
    .toEqual({ kind: 'photo_album', albumSlug: 'cape-horn-11-7' });
  expect(parseImportLink('https://iantruongphotography.com/albumx/cape-horn-11-7'))
    .toEqual({ kind: 'photo_album', albumSlug: 'cape-horn-11-7' });
});
