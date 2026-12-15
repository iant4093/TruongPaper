import { Dropdown } from './Dropdown';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { ChevronLeft, ChevronRight, Search, SlidersHorizontal, Star } from 'lucide-react';
import type { WorkshopBrowsePage, WorkshopBrowseQuery, WorkshopSort } from '../types/ipc';
import { useAppStore } from '../store/useAppStore';
import { parseImportLink } from '../lib/importLinks';
import { Thumb } from './ui';
import { plural, rustTrim, workshopTypeFromTags } from '../lib/format';
import { safeWorkshopPreviewUrl } from './WorkshopPreviewModal';

const DEFAULT_QUERY: WorkshopBrowseQuery = { search: '', sort: 'trending', page: 1, days: 7, tags: [] };

/** Escape a value for a double-quoted CSS attribute selector (CSS.escape
 *  when available, else manual quote/backslash/LF/CR/FF/control escaping). */
const escapeCssAttributeValue = (value: string): string => {
  try {
    const css = (globalThis as { CSS?: { escape?: unknown } }).CSS;
    if (css && typeof css.escape === 'function') return (css.escape as (v: string) => string)(value);
  } catch { /* fall through to manual */ }
  let out = '';
  for (const ch of value) {
    if (ch === '\n') out += '\\a ';
    else if (ch === '\r') out += '\\d ';
    else if (ch === '\f') out += '\\c ';
    else if (ch === '"' || ch === '\\') out += `\\${ch}`;
    else {
      const code = ch.codePointAt(0) ?? 0;
      out += code < 0x20 || code === 0x7f ? `\\${code.toString(16)} ` : ch;
    }
  }
  return out;
};
const count = (value: number) => new Intl.NumberFormat(undefined, { notation: 'compact', maximumFractionDigits: 1 }).format(value);

/** Guarded error text: a throwing `message` getter or `toString` on the
 *  caught value must never escape a catch into the caller. */
const safeErrorText = (error: unknown): string => {
  try {
    if (error instanceof Error) {
      try {
        const message: unknown = error.message;
        if (typeof message === 'string' && message) return message;
      } catch { /* fall through to String(error) */ }
    }
  } catch { return 'Unknown error'; }
  try {
    const text = String(error);
    return text || 'Unknown error';
  } catch { return 'Unknown error'; }
};

/** Guarded field read: a throwing getter yields the fallback. */
const safeReadValue = <T,>(read: () => T, fallback: T): T => {
  try { return read(); } catch { return fallback; }
};

/** Guarded stranded-focus verdict: a throwing activeElement/body read
 *  reads as not provably on <body> instead of escaping the settle. */
const safeFocusIsBody = (): boolean => {
  try { return document.body !== null && document.activeElement === document.body; } catch { return false; }
};
/** Guarded focus: a throwing/non-function focus() reads as not landed
 *  so settle rights stay preserved for the next trigger. */
const safeFocusElement = (el: unknown): boolean => {
  try {
    if (!el || typeof (el as { focus?: unknown }).focus !== 'function') return false;
    (el as HTMLElement).focus();
    return true;
  } catch { return false; }
};

export const WorkshopBrowser: React.FC<{ active?: boolean }> = ({ active = true }) => {
  const [query, setQuery] = useState(DEFAULT_QUERY);
  const [input, setInput] = useState('');
  const [data, setData] = useState<WorkshopBrowsePage | null>(null);
  // Last successful page/total, PRESERVED across browse errors: the error
  // path below clears `data` (so a stale page never poses as the failed
  // query's results), but the pager must stay available on error so the
  // user can STEP BACK from a deterministically failing page (e.g. a
  // page beyond the last) instead of Retry-ing the same page forever.
  // Keyed by query signature (search/sort/days/tags, page excluded): a
  // retained pager belongs to the query that earned it, never to a later
  // failed query with different filters.
  const [lastGoodPager, setLastGoodPager] = useState<{ page: number; totalPages: number; signature: string } | null>(null);
  // Last-good tag groups PRESERVED across errors (data is cleared on error):
  // the active tag filter + Miscellaneous toggles render from these so a tag
  // can still be cleared individually until a retry succeeds.
  const [lastGoodTagGroups, setLastGoodTagGroups] = useState<WorkshopBrowsePage['tagGroups']>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [retry, setRetry] = useState(0);
  const [more, setMore] = useState(false);
  const [previewing, setPreviewing] = useState<string | null>(null);
  const inspect = useAppStore((s) => s.inspectWorkshopUrl);
  const closePreview = useAppStore((s) => s.closeWorkshopPreview);
  const openAuth = useAppStore((s) => s.openSteamAuthModal);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const guest = useAppStore((s) => s.guestAvailability);
  // Shape-guarded: a non-array wallpapers list, null/foreign entries, or a
  // non-string workshopId degrade to "not installed" per entry instead of
  // throwing the tile render.
  const installedIds = useMemo(() => {
    try {
      if (!Array.isArray(wallpapers)) return new Set<string>();
      const ids = new Set<string>();
      for (const w of wallpapers) {
        try {
          const workshopId: unknown = (w as { workshopId?: unknown } | null)?.workshopId;
          if (typeof workshopId === 'string' && workshopId) ids.add(workshopId);
        } catch { /* skip this entry */ }
      }
      return ids;
    } catch { return new Set<string>(); }
  }, [wallpapers]);
  const loadGuestAvailability = useAppStore((s) => s.loadGuestAvailability);
  const previewRequest = useRef(0);
  const top = useRef<HTMLDivElement>(null);
  const searchInputRef = useRef<HTMLInputElement>(null);
  // Pending debounced search, stored (not discarded) when the debounce
  // timer fires after the preview token moved: a preview click inside the
  // debounce window bumps the token, and the typed search must be re-armed
  // for the latest box value instead of being lost until the next keystroke.
  // While a preview modal is actually open the search stays pending (pushing
  // it through setQuery would close that preview); the modal-close effect
  // below re-arms it.
  const inputRef = useRef(input);
  inputRef.current = input;
  const previewingRef = useRef<string | null>(null);
  previewingRef.current = previewing;
  const pendingSearchRef = useRef<string | null>(null);
  const debounceTimerRef = useRef<number | undefined>(undefined);
  const armDebounce = useCallback(() => {
    if (debounceTimerRef.current !== undefined) window.clearTimeout(debounceTimerRef.current);
    pendingSearchRef.current = inputRef.current;
    const scheduledForPreviewRequest = previewRequest.current;
    debounceTimerRef.current = window.setTimeout(() => {
      debounceTimerRef.current = undefined;
      const latest = inputRef.current;
      if (parseImportLink(latest)?.kind === 'steam_workshop') { pendingSearchRef.current = null; return; }
      // Guarded live read: a throwing getState/inspectedWorkshop getter
      // reads as "no preview open" instead of throwing the debounce timer.
      const previewOpenNow = safeReadValue(() => useAppStore.getState().inspectedWorkshop, undefined);
      if (previewOpenNow || previewingRef.current) { pendingSearchRef.current = latest; return; }
      if (previewRequest.current !== scheduledForPreviewRequest) {
        // Token moved again during this window: re-arm for the latest box
        // value under the current token instead of dropping the search.
        pendingSearchRef.current = latest;
        armDebounce();
        return;
      }
      pendingSearchRef.current = null;
      setQuery((q) => q.search === latest.trim() ? q : { ...q, search: latest.trim(), page: 1 });
    }, 450);
  }, []);
  // This view stays mounted but hidden between Workshop tabs. Becoming active again
  // lands focus in the search box (the control that hid may have unmounted/was hidden);
  // becoming hidden cancels any in-flight preview, like unmounting used to.
  const wasActiveRef = useRef(false);
  useEffect(() => {
    if (active && !wasActiveRef.current) searchInputRef.current?.focus();
    wasActiveRef.current = active;
    if (!active) {
      previewRequest.current++; closePreview(); setPreviewing(null); previewingRef.current = null;
      // The token bump superseded any debounce armed under the old token:
      // re-arm the pending search under the new token so it is not lost
      // while this tab is hidden (it applies on return / its timer defers).
      if (pendingSearchRef.current !== null) armDebounce();
    }
  }, [active, closePreview, armDebounce]);

  // A preview error belongs to the search/filter context it failed in: changing
  // the search, a filter/sort, the page, or the tab must clear it, not only
  // the next preview attempt (which is where it was previously cleared). A
  // query change also cancels any preview from the old context: bump the
  // request token and close the store preview (which itself invalidates an
  // in-flight inspect in the store), so a late inspect cannot open a modal
  // for results the user has already moved away from.
  const prevQueryRef = useRef({ search: query.search, sort: query.sort, days: query.days, tags: query.tags, page: query.page });
  useEffect(() => {
    setPreviewError(null);
    const prev = prevQueryRef.current;
    const cur = { search: query.search, sort: query.sort, days: query.days, tags: query.tags, page: query.page };
    prevQueryRef.current = cur;
    if (prev.search !== cur.search || prev.sort !== cur.sort || prev.days !== cur.days
      || prev.page !== cur.page || JSON.stringify(prev.tags) !== JSON.stringify(cur.tags)) {
      previewRequest.current += 1;
      closePreview();
      setPreviewing(null);
      // This bump superseded any debounce armed under the old token:
      // re-dispatch it now (for the latest box value) instead of losing it.
      // A debounced search applying itself clears the pending slot before
      // setQuery, so this does not re-arm its own application.
      if (pendingSearchRef.current !== null) armDebounce();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [active, query.search, query.sort, query.days, query.tags, query.page]);

  useEffect(() => {
    armDebounce();
    return () => {
      if (debounceTimerRef.current !== undefined) {
        window.clearTimeout(debounceTimerRef.current);
        debounceTimerRef.current = undefined;
      }
    };
  }, [input, armDebounce]);

  useEffect(() => {
    let cancelled = false;
    const signature = JSON.stringify({ search: query.search, sort: query.sort, days: query.days, tags: query.tags });
    setLoading(true); setError(null);
    // Promise-normalized invocation: a synchronous throw from invoke()
    // (or a non-promise return) must route into the error handler below
    // instead of escaping the effect with `loading` stranded true and
    // no error banner — the call itself stays synchronous.
    let browsePromise: Promise<WorkshopBrowsePage>;
    try {
      browsePromise = Promise.resolve(invoke<WorkshopBrowsePage>('steam_browse_workshop', { query }));
    } catch (err) {
      browsePromise = Promise.reject(err);
    }
    void browsePromise.then((page) => {
      if (!cancelled) {
        // Shape guard: a null page or non-array items is a failed browse,
        // not an empty result — surface the error+Retry path (and clear
        // any previous page) instead of storing a page the render map
        // would throw on. The totals/page/tagGroups are guarded the same
        // way (each read once, safely): a malformed totalItems/page
        // (non-finite) or a non-array tagGroups is a failed browse, never
        // a page the results line (:444) or the tag filters (:308) throw on.
        const pageItems: unknown = safeReadValue(() => page?.items, undefined);
        const pageTotalItems: unknown = safeReadValue(() => page?.totalItems, undefined);
        const pageNumber: unknown = safeReadValue(() => page?.page, undefined);
        const pageTotalPages: unknown = safeReadValue(() => page?.totalPages, undefined);
        const pageTagGroups: unknown = safeReadValue(() => page?.tagGroups, undefined);
        // page/totalItems integer guards: finite INTEGERS >= 0, like
        // totalPages — a fractional/negative count is a failed browse,
        // never a page the results line/pager math renders fractional.
        const isValidNonNegativeInteger = (v: unknown): v is number => typeof v === 'number' && Number.isInteger(v) && v >= 0;
        // Page numbers are 1-based: page 0 (or negative/fractional) is a
        // malformed browse response, never a renderable page — the pager
        // math/steppers below assume a positive page.
        const isValidPositiveInteger = (v: unknown): v is number => typeof v === 'number' && Number.isInteger(v) && v >= 1;
        // totalPages shape guard: a finite INTEGER >= 0 (0 only for an
        // empty result set). It is deliberately NOT required to be
        // >= page: a beyond-last success legitimately reports
        // totalPages < page (see the retained-pager handling below).
        const isValidTotalPages = (v: unknown): v is number => typeof v === 'number' && Number.isInteger(v) && v >= 0;
        if (!page || !Array.isArray(pageItems) || !isValidNonNegativeInteger(pageTotalItems) || !isValidPositiveInteger(pageNumber) || !isValidTotalPages(pageTotalPages) || !Array.isArray(pageTagGroups)) {
          setData(null); setError('Unexpected response from Steam Workshop.'); setLoading(false); return;
        }
        // Store the validated SNAPSHOT fields, not the raw page object:
        // every later read (pager math, results line) then sees the exact
        // values that passed the guard, never a second getter read.
        setData({ items: pageItems, totalItems: pageTotalItems, page: pageNumber, totalPages: pageTotalPages, tagGroups: pageTagGroups } as WorkshopBrowsePage); setLoading(false);
        setLastGoodTagGroups(pageTagGroups);
        // Remember the last good pagination (retained across a later
        // error, and across a beyond-last success that reports no pages:
        // stepping back from there needs a total to render against).
        setLastGoodPager((prev) => (pageTotalPages > 1
          ? { page: pageNumber, totalPages: pageTotalPages, signature }
          : pageNumber > 1 && pageItems.length === 0 && prev && prev.totalPages > 1 && prev.signature === signature ? prev
            : { page: pageNumber, totalPages: pageTotalPages, signature }));
      }
    }, (err) => {
      // Clear the previous successful page on error: keeping it made the
      // results/tag groups pose as the FAILED query's, with a stale
      // totalPages from different filters. The PAGINATION survives via
      // lastGoodPager (set on success, untouched here), so Previous can
      // step back from the failed page; Retry alone would loop forever
      // on a deterministic failure such as a page beyond the last.
      // Empty-string errors must not store verbatim: '' is falsy, so the
      // error banner never rendered (and the failure looked like empty
      // results). Fall back like the other error paths.
      if (!cancelled) { setData(null); setError(safeErrorText(err)); setLoading(false); }
    });
    return () => { cancelled = true; };
  }, [query, retry]);

  useEffect(() => {
    // Items guarded: a null/foreign entry or a non-string workshopId never
    // reaches the loader (it keys availability by workshop id) — only
    // usable string ids are probed, each read once safely.
    try {
      const items: unknown = safeReadValue(() => data?.items, undefined);
      if (!Array.isArray(items) || items.length === 0) return;
      const ids = items.flatMap((item) => {
        try {
          if (!item || typeof item !== 'object') return [];
          const workshopId: unknown = (item as { workshopId?: unknown }).workshopId;
          return typeof workshopId === 'string' && workshopId ? [workshopId] : [];
        } catch { return []; }
      });
      // Dedupe by workshopId: a page carrying the same id twice must probe
      // it once, not send duplicate ids to the availability loader.
      const uniqueIds = [...new Set(ids)];
      if (uniqueIds.length > 0) {
        // Promise-normalized + catch-contained: a rejecting (or sync-
        // throwing) availability probe must never surface as an unhandled
        // rejection — tiles simply stay unbadged.
        void Promise.resolve().then(() => loadGuestAvailability(uniqueIds)).catch(() => { /* guarded probe */ });
      }
    } catch { /* guarded: a failed probe trigger leaves tiles unbadged */ }
  }, [data, loadGuestAvailability]);

  // Loading unmounts the result tiles and disables pagination: focus held
  // there drops to <body>. When the load settles, return it to the search box
  // — only if focus was in the grid/pagination and was actually lost.
  const hadGridFocusRef = useRef(false);
  const prevLoadingRef = useRef(loading);
  useEffect(() => {
    const was = prevLoadingRef.current;
    prevLoadingRef.current = loading;
    // Guarded settle: a throwing activeElement/body read reads as not
    // stranded; a throwing search focus preserves the had-focus record
    // for the next settle instead of consuming it before the throw.
    if (was && !loading && hadGridFocusRef.current && safeFocusIsBody()) {
      if (safeFocusElement(searchInputRef.current)) hadGridFocusRef.current = false;
    }
  }, [loading]);

  // Unmounting cancels any preview this view started, in the store too, so a late
  // inspect response cannot open the modal after the user has left.
  useEffect(() => () => { previewRequest.current++; closePreview(); }, [closePreview]);
  // Tiles are disabled while a preview opens, which drops the focused tile
  // to <body>. Remember the activated tile so focus can be restored to it
  // when the preview settles (failure) or its modal closes (success) — not
  // only when a later browse load settles.
  const activatedTileRef = useRef<string | null>(null);
  // Guarded selector: a throwing inspectedWorkshop/workshopId getter (or a
  // non-string id) reads as no preview (null), never a selector throw.
  const inspectedId = useAppStore((s) => {
    try {
      const raw: unknown = s.inspectedWorkshop?.workshopId;
      return typeof raw === 'string' && raw ? raw : null;
    } catch { return null; }
  });
  const focusPreviewTile = useCallback((id: string) => {
    const escaped = escapeCssAttributeValue(id);
    // An invalid selector (exotic id) is "no tile", never a throw.
    try { document.querySelector<HTMLElement>(`[data-workshop-tile="${escaped}"]`)?.focus(); } catch { /* no tile to restore */ }
  }, []);
  const prevInspectedRef = useRef<string | null>(null);
  useEffect(() => {
    const prev = prevInspectedRef.current;
    prevInspectedRef.current = inspectedId;
    if (prev !== null && inspectedId === null) {
      // The modal that held a pending search back is closed: re-arm its
      // debounce for the latest box value now.
      if (pendingSearchRef.current !== null) armDebounce();
    }
    if (prev !== null && inspectedId === null && activatedTileRef.current) {
      const id = activatedTileRef.current;
      activatedTileRef.current = null;
      // The modal's own focus cleanup runs after this effect, and the
      // dialog is still animating out (focus inside it) for several
      // frames: retry until the dialog is gone and focus has actually
      // landed on <body>, bounded so a user focus move wins immediately.
      let attempts = 0;
      const tryRestore = () => {
        // Guarded frame reads: a throwing querySelector/activeElement
        // read aborts this attempt instead of escaping the rAF loop.
        let dialog: Element | null = null;
        try { dialog = document.querySelector('[role="dialog"]'); } catch { dialog = null; }
        let ae: Element | null = null;
        try { ae = document.activeElement; } catch { ae = null; }
        let inDialog = false;
        try { inDialog = dialog !== null && ae instanceof Node && dialog.contains(ae); } catch { inDialog = false; }
        const onBody = ((): boolean => { try { return ae !== null && ae === document.body; } catch { return false; } })();
        if (active && onBody && !dialog) { focusPreviewTile(id); return; }
        if (attempts++ < 120 && (onBody || inDialog)) requestAnimationFrame(tryRestore);
      };
      requestAnimationFrame(tryRestore);
    }
  }, [inspectedId, active, focusPreviewTile, armDebounce]);
  const preview = async (id: string) => {
    const request = ++previewRequest.current;
    activatedTileRef.current = id;
    previewingRef.current = id;
    setPreviewing(id); setPreviewError(null);
    // This bump superseded the armed debounce's token: re-arm it under the
    // new token so the pending search is rescheduled, not discarded. If
    // this preview opens a modal, the timer defers until the modal closes.
    if (pendingSearchRef.current !== null) armDebounce();
    try {
      const inspected: unknown = await inspect(id);
      // Null-resolve: an inspect that resolves without a preview (nullish
      // result, or the store never published one) opened no modal — surface
      // that as a preview error instead of silently re-enabling the tile.
      if (request === previewRequest.current) {
        let published = false;
        try { published = !!useAppStore.getState().inspectedWorkshop; } catch { published = false; }
        if (inspected === null || inspected === undefined || !published) {
          setPreviewError('Could not load that Workshop item. Try again.');
        }
      }
    }
    catch (err) { if (request === previewRequest.current) setPreviewError(safeErrorText(err)); }
    finally {
      if (request === previewRequest.current) {
        previewingRef.current = null;
        setPreviewing(null);
        if (pendingSearchRef.current !== null) armDebounce();
        // Settle without a modal (inspect failed): restore the activated
        // tile if the disable dropped focus to <body>. When a modal did
        // open it owns focus now; the inspected-id effect above restores
        // the tile when that modal closes instead.
        requestAnimationFrame(() => {
          if (request !== previewRequest.current) return;
          // Guarded frame reads: a throwing getState/inspectedWorkshop or
          // activeElement read reads as "not stranded" (no restore) instead
          // of escaping the frame.
          const previewOpenAtFrame = safeReadValue(() => useAppStore.getState().inspectedWorkshop, undefined);
          let stranded = false;
          try { stranded = document.activeElement === document.body; } catch { stranded = false; }
          if (!previewOpenAtFrame && stranded) focusPreviewTile(id);
        });
      } else if (pendingSearchRef.current !== null) {
        // Superseded settle (e.g. the tab-hide bump above): its token no
        // longer owns the armed debounce, so re-arm a still-pending
        // search under the current token instead of dropping it.
        armDebounce();
      }
    }
  };
  const update = (partial: Partial<WorkshopBrowseQuery>) => {
    // Resubmitting the unchanged search at page 1 is a no-op: don't mint a new
    // query object (which would refetch) when nothing actually changed.
    const next = { ...query, ...partial, page: 1 };
    if (JSON.stringify(next) === JSON.stringify(query)) {
      // Unchanged-search resubmit of a FAILED page retries that page
      // instead of no-oping (the error banner's Retry made explicit).
      if (error) setRetry((n) => n + 1);
      return;
    }
    setQuery(next);
  };
  // Tag-group derivations guarded: a non-array groups shape (or a group
  // with non-array tags / null entries) degrades to no groups/tags for
  // that slice instead of throwing the filters render.
  const sanitizedTagGroups = (groups: unknown): WorkshopBrowsePage['tagGroups'] =>
    Array.isArray(groups)
      ? groups.flatMap((g) => {
          try {
            // Single-read group-name snapshot: the name is read ONCE and the
            // snapshot below reuses it (a throwing/changing getter on a
            // second read can neither drop the group nor pair a new name
            // with the tags validated under the old one).
            const groupName: unknown = g && typeof g === 'object' ? (g as { name?: unknown }).name : undefined;
            if (typeof groupName !== 'string') return [];
            const rawTags: unknown = (g as { tags?: unknown }).tags;
            // Tags sanitized: string, non-blank (Rust-trim), deduped within
            // the group (first wins) — a blank/duplicate tag can never mint
            // an empty or duplicate-key filter row.
            const seenTags = new Set<string>();
            const tags = Array.isArray(rawTags)
              ? rawTags.flatMap((t) => {
                  try {
                    if (!t || typeof t !== 'object') return [];
                    const tag: unknown = (t as { tag?: unknown }).tag;
                    if (typeof tag !== 'string' || !rustTrim(tag) || seenTags.has(tag)) return [];
                    // Label read/validated BEFORE claiming the dedupe slot:
                    // a throwing label getter (or a blank string label)
                    // skips THIS entry without poisoning seenTags, so a
                    // later valid entry for the same tag can still enter.
                    // A missing/non-string label falls back to the tag
                    // itself, as before; only a present-BLANK label skips.
                    const label: unknown = (t as { label?: unknown }).label;
                    if (typeof label === 'string' && !rustTrim(label)) return [];
                    seenTags.add(tag);
                    return [{ tag, label: typeof label === 'string' ? label : tag }];
                  } catch { return []; }
                })
              : [];
            return [{ name: groupName, tags }];
          } catch { return []; }
        })
      : [];
  const rawEffectiveTagGroups: unknown = safeReadValue(() => data?.tagGroups, undefined);
  const effectiveTagGroups = Array.isArray(rawEffectiveTagGroups)
    ? sanitizedTagGroups(rawEffectiveTagGroups)
    : sanitizedTagGroups(lastGoodTagGroups);
  const chooseTag = (name: string, value: string) => {
    const group = effectiveTagGroups.find((g) => g.name === name);
    update({ tags: [...query.tags.filter((tag) => !group?.tags.some((t) => t.tag === tag)), ...(value ? [value] : [])] });
  };
  const changePage = (page: number) => {
    if (query.page === page) {
      // Stepper landing on the CURRENT page (e.g. typed jump = current+1,
      // then Previous steps back onto it): no query change and no fetch, so
      // the displayedPage-keyed draft resync never runs — resync the draft
      // to the target here or the box stays stale and every repeated
      // Previous re-steps from the stale typed value onto the same page.
      setJumpDraft(String(page));
      // Already on that page in the query: only a failed load of it refetches it.
      if (error) setRetry((n) => n + 1);
    } else {
      setQuery((q) => (q.page === page ? q : { ...q, page }));
    }
    scrollToTop(top.current);
  };
  // Steam pages hold 30 results, so use a column count that divides 30 (no half-empty last row).
  const gridRef = useRef<HTMLDivElement>(null);
  const [cols, setCols] = useState(3);
  useEffect(() => {
    const node = gridRef.current;
    if (!node || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(([entry]) => setCols(columnsFor(entry.contentRect.width)));
    observer.observe(node);
    return () => observer.disconnect();
  }, []);
  const selectFilter = (name: string, label: string) => {
    const group = effectiveTagGroups.find((g) => g.name === name);
    return <div className="workshop-filter" key={name}><span>{label}</span>
      <Dropdown label={`Workshop ${label.toLowerCase()}`}
        value={query.tags.find((t) => group?.tags.some((tag) => tag.tag === t)) ?? ''}
        options={[['', 'All'], ...(group?.tags ?? []).map((tag) => [tag.tag, tag.label] as const)]}
        onChange={(tag) => chooseTag(name, tag)} />
    </div>;
  };

  // Page-jump draft lifted here so Prev/Next flush it first: clicking Next
  // with an uncommitted typed page must step from that committed page, not
  // from the stale fetched page the click handlers closed over.
  const [jumpDraft, setJumpDraft] = useState('');
  // Render-path page-positive guard (round-54 fetch guard parity): the
  // FETCH path rejects page < 1, but the DISPLAY path must clamp too —
  // a 0/negative/fractional/non-finite page (query state or a foreign
  // data shape) displays as page 1, never "Page 0" or a stale draft.
  const displayedPage = ((): number => {
    const raw: unknown = data ? (error ? query.page : data.page) : query.page;
    return typeof raw === 'number' && Number.isFinite(raw) ? Math.max(1, Math.floor(raw)) : 1;
  })();
  // Load identity (shop/sort/filter epoch): a filter/sort change that
  // lands back on the SAME page number must still resync the jump draft
  // to that page — keying the resync on the page number alone left a
  // stale typed draft (e.g. "5") in the box over the new query's page 1.
  const querySignature = JSON.stringify({ search: query.search, sort: query.sort, days: query.days, tags: query.tags });
  useEffect(() => { setJumpDraft(String(displayedPage)); }, [displayedPage, querySignature]);
  // Pager total: the live page's when it has one, else the last good
  // success's FOR THIS QUERY SIGNATURE (on error `data` is cleared). The
  // pager renders from the preserved total so step-back survives an
  // error; Previous steps from the FAILED query page (`displayedPage`
  // falls back to `query.page` with no data), never from a stale
  // last-good page number. A failed page-1 query under NEW filters has
  // no last-good of its own — suppressing the pager there avoids an
  // inert "Page 1 of N" over a total this query never earned.
  const lastGoodForQuery = lastGoodPager && lastGoodPager.signature === querySignature ? lastGoodPager : null;
  const pagerTotalPages = data && data.totalPages > 1 ? data.totalPages : (lastGoodForQuery?.totalPages ?? data?.totalPages ?? 1);
  const showPager = !!lastGoodForQuery && lastGoodForQuery.totalPages > 1
    && (!data || data.totalPages > 1 || query.page > 1);
  // Clamp the flushed jump draft against the PAGER total, not the raw
  // page total: a beyond-last success reports totalPages 1 while the
  // retained pager total is the real one — clamping to 1 wrongly
  // disabled Previous and stepped Next from page 1.
  const flushedJumpPage = (() => {
    if (!data || pagerTotalPages < 1 || !jumpDraft.trim()) return null;
    const wanted = Math.round(Number(jumpDraft));
    if (!Number.isFinite(wanted)) return null;
    // Never clamp BELOW the actual page: a beyond-last success reports
    // totalPages below the real current page (data.page), and clamping the
    // flushed draft to the pager total there would step Previous/Next from
    // a page the user is not on. The upper bound is therefore the greater
    // of the pager total and the actual displayed page.
    const actualPage = typeof displayedPage === 'number' && Number.isFinite(displayedPage) ? displayedPage : 1;
    return Math.min(Math.max(pagerTotalPages, actualPage), Math.max(1, wanted));
  })();
  const paginationBasePage = flushedJumpPage ?? displayedPage;
  const stepPage = (delta: number) => changePage(paginationBasePage + delta);
  // Tabbing OUT of the pager from a Prev/Next button (either direction)
  // blur-commits the typed jump page, mirroring PageJump's own input-blur
  // commit to a non-pager target: without it, a draft typed in the jump
  // box and tabbed through the step buttons silently never commits.
  const commitJumpIfLeavingPager = (event: React.FocusEvent<HTMLButtonElement>) => {
    const next = event.relatedTarget as Node | null;
    const pager = event.currentTarget.closest('.workshop-pagination');
    if (next instanceof Node && pager?.contains(next)) return;
    // Pager disabled by loading: skip the blur-commit (the steppers flush
    // the draft themselves on click; a commit mid-load would race the
    // in-flight fetch). The steppers' own click flush already happened.
    if (loading) return;
    if (flushedJumpPage === null) {
      // Empty/invalid draft: reset it to the current page on pager exit
      // instead of leaving the stale text for the next pager visit.
      setJumpDraft(String(displayedPage));
      return;
    }
    if (flushedJumpPage !== displayedPage) changePage(flushedJumpPage);
  };

  const safeTotalItems = safeReadValue(() => data?.totalItems, undefined);
  const safeDataPage = safeReadValue(() => data?.page, undefined);
  const resultsInfoText = loading ? 'Loading Steam Workshop…'
    : !error && data
      ? `${typeof safeTotalItems === 'number' && Number.isFinite(safeTotalItems) ? (safeTotalItems === 1 ? plural(1, 'wallpaper') : `${safeTotalItems.toLocaleString()} wallpapers`) : ''} · Page ${typeof safeDataPage === 'number' && Number.isFinite(safeDataPage) ? safeDataPage.toLocaleString() : ''}`
      : '';
  // Browse tiles deduped by workshopId (first occurrence wins): a page
  // carrying the same id twice would otherwise render two tiles with the
  // same React key and the same description element id. The deduped
  // workshopId is snapshotted ALONGSIDE the item: the tile render reuses
  // this one read instead of re-reading `item.workshopId`, so a changing
  // getter cannot pair the dedupe verdict with a different (duplicate)
  // id at render.
  const browseTileItems: Array<{ workshopId: string; item: WorkshopBrowsePage['items'][number] }> = (() => {
    try {
      const rawItems: unknown = safeReadValue(() => data?.items, undefined);
      if (!Array.isArray(rawItems)) return [];
      const seen = new Set<string>();
      const out: Array<{ workshopId: string; item: WorkshopBrowsePage['items'][number] }> = [];
      for (const item of rawItems) {
        try {
          if (!item || typeof item !== 'object') continue;
          const wid: unknown = safeReadValue(() => (item as { workshopId?: unknown }).workshopId, undefined);
          if (typeof wid !== 'string' || !wid || seen.has(wid)) continue;
          seen.add(wid);
          out.push({ workshopId: wid, item: item as WorkshopBrowsePage['items'][number] });
        } catch { /* skip this entry */ }
      }
      return out;
    } catch { return []; }
  })();

  return <div ref={top} className="workshop-discover"
    onFocusCapture={(event) => {
      if ((event.target as HTMLElement).closest?.('.workshop-browse-grid, .workshop-pagination')) hadGridFocusRef.current = true;
    }}
    onBlurCapture={(event) => {
      const next = event.relatedTarget as Node | null;
      if (next && !(next instanceof Element && next.closest?.('.workshop-browse-grid, .workshop-pagination'))) hadGridFocusRef.current = false;
    }}>
    <div className="workshop-search-row">
      <form className="workshop-search" onSubmit={(e) => {
        e.preventDefault();
        const target = parseImportLink(input);
        if (target?.kind === 'steam_workshop') void preview(target.workshopId);
        else update({ search: input.trim() });
      }}>
        <Search size={16} aria-hidden="true" />
        <input ref={searchInputRef} aria-label="Search Steam Workshop" type="search" maxLength={200} placeholder="Search wallpapers, or paste a Workshop link or ID…" value={input} onChange={(e) => setInput(e.target.value)} />
        <button className="button" type="submit">Search</button>
      </form>
    </div>
    <div className="workshop-filters">
      <div className="workshop-filter"><span>Sort</span>
        <Dropdown label="Workshop sort" value={query.sort}
          options={[['trending', 'Trending'], ['most_subscribed', 'Most subscribed'], ['newest', 'Newest'], ['top_rated', 'Top rated']]}
          onChange={(sort: WorkshopSort) => update({ sort })} />
      </div>
      {query.sort === 'trending' && <div className="workshop-filter"><span>Period</span>
        <Dropdown label="Trending period" value={query.days}
          options={[[7, 'This week'], [30, 'This month'], [90, '3 months'], [365, 'This year'], [-1, 'All time']]}
          onChange={(days) => update({ days })} />
      </div>}
      <button className="button" aria-expanded={more} onClick={() => setMore(!more)}><SlidersHorizontal size={14} />Filters{query.tags.length > 0 ? ` (${query.tags.length})` : ''}</button>
      {(query.tags.length > 0 || query.search) && <button className="button button-quiet" onClick={() => { setInput(''); update({ search: '', tags: [] }); searchInputRef.current?.focus(); }}>Clear</button>}
    </div>
    {more && <div className="card workshop-more-filters">
      {selectFilter('Type', 'Type')}{selectFilter('Genre', 'Genre')}{selectFilter('Resolution', 'Resolution')}{selectFilter('Age Rating', 'Age rating')}
      <div className="workshop-tags">{effectiveTagGroups.find((g) => g.name === 'Miscellaneous')?.tags.map((tag) => <label key={tag.tag}>
        <input type="checkbox" checked={query.tags.includes(tag.tag)} onChange={(e) => update({ tags: e.target.checked ? [...query.tags, tag.tag] : query.tags.filter((t) => t !== tag.tag) })} />{tag.label}
      </label>)}</div>
    </div>}
    <div className="workshop-results-info" role="status">
      {resultsInfoText}
    </div>
    {error && <div className="workshop-error" role="alert"><span>{error}</span><button className="button" onClick={() => { setRetry((n) => n + 1); searchInputRef.current?.focus(); }}>Retry</button></div>}
    {previewError && <div className="workshop-error" role="alert"><span>{previewError}</span>
      {/^(sign in to steam|steam login required)/i.test(previewError) && <button className="button" onClick={openAuth}>Sign in</button>}</div>}
    <div ref={gridRef} className="wallpaper-grid workshop-browse-grid" aria-busy={loading}
      style={{ gridTemplateColumns: `repeat(${cols}, minmax(0, 1fr))` }}>
      {!loading && !error && browseTileItems.map(({ workshopId: tileId, item }) => {
        // Tile shape guards: a null/foreign item is skipped (never a
        // throwing tile), a non-array tags reads as [] (the type falls
        // back to "Wallpaper"), and the other shown fields read once,
        // safely, into plain values. The tile id is the deduped SNAPSHOT
        // workshopId from browseTileItems — never a re-read of the live
        // item (a changing getter could otherwise duplicate the key).
        if (!item || typeof item !== 'object') return null;
        if (!tileId) return null;
        const rawTags: unknown = safeReadValue(() => item.tags, undefined);
        const tileTags: string[] = Array.isArray(rawTags) ? rawTags.filter((t): t is string => typeof t === 'string') : [];
        const tileTitleValue: unknown = safeReadValue(() => item.title, undefined);
        const tileTitle = typeof tileTitleValue === 'string' ? tileTitleValue : '';
        const tileAuthorValue: unknown = safeReadValue(() => item.author, undefined);
        const tileAuthor = typeof tileAuthorValue === 'string' && tileAuthorValue ? tileAuthorValue : 'Workshop creator';
        const tileSubscribersValue: unknown = safeReadValue(() => item.subscribers, undefined);
        // Non-negative subscribers: a negative count must never render
        // "-5 subscribers".
        const tileSubscribers = typeof tileSubscribersValue === 'number' && Number.isFinite(tileSubscribersValue) ? Math.max(0, tileSubscribersValue) : 0;
        const tileRatingValue: unknown = safeReadValue(() => item.rating, undefined);
        // Rating clamped to the 0..5 star scale: "7/5" (or a negative
        // rating passing the >0 gate) can never render.
        const tileRating = typeof tileRatingValue === 'number' && Number.isFinite(tileRatingValue) ? Math.max(0, Math.min(5, tileRatingValue)) : 0;
        const tilePreviewUrl: unknown = safeReadValue(() => item.previewUrl, undefined);
        const tileType = workshopTypeFromTags(tileTags);
        return <button key={tileId} type="button" className="workshop-result card" data-workshop-tile={tileId} aria-label={`Preview ${tileTitle}`} aria-describedby={`workshop-tile-desc-${tileId}`} onClick={() => void preview(tileId)} disabled={!!previewing}>
        <Thumb src={safeWorkshopPreviewUrl(tilePreviewUrl as string | null | undefined)} alt={tileTitle} height={150} lazy />
        {/* The aria-label above would otherwise suppress this metadata for
            assistive tech (a button's name replaces its contents): the
            body is the tile's accessible DESCRIPTION, carrying type,
            author, subscribers/rating and the badges. */}
        <div className="workshop-result-body" id={`workshop-tile-desc-${tileId}`}><div className="workshop-result-type"><span>{tileType}</span><span>{safeReadValue(() => (guest && typeof guest === 'object' ? (guest as Record<string, unknown>)[tileId] : undefined), undefined) === 'available' && tileType !== 'Application' && <span className="workshop-mirror-badge" title="Available on GGNetwork, a third-party mirror">GGNetwork</span>}{installedIds.has(tileId) ? 'Installed' : previewing === tileId ? 'Opening…' : ''}</span></div>
          <div className="workshop-result-title" title={tileTitle}>{tileTitle}</div>
          <div className="workshop-result-author">{tileAuthor}</div>
          <div className="workshop-result-stats"><span>{tileSubscribers === 1 ? plural(1, 'subscriber') : `${count(tileSubscribers)} subscribers`}</span>{tileRating > 0 ? <span aria-label={`${tileRating} out of 5 stars`}><Star size={11} fill="currentColor" />{tileRating}/5</span> : <span className="workshop-result-unrated">Not rated</span>}</div>
        </div>
      </button>;
      })}
      {loading && Array.from({ length: cols * 2 }, (_, i) => <div className="workshop-skeleton card" key={i}><div /><span /></div>)}
    </div>
    {!loading && !error && Array.isArray(data?.items) && browseTileItems.length === 0 && <div className="workshop-empty">No wallpapers match these filters. Try a different search or clear the filters.</div>}
    {showPager && <div className="workshop-pagination">
      {/* On error the pagination reflects the failed query page (e.g. page 1 after
          a filter change), not the stale last-good data.page. Previous steps back
          from the FAILED page under the current filters (clamped at 1), so it can
          never jump to a stale last-good page number from the old filters; the
          error banner's Retry refetches the failed page itself. Forward
          navigation stays disabled while errored. */}
      {/* mousedown preventDefault: keep the jump input's blur commit (and
          the loading-disable it triggers) from pre-empting the click —
          the click handler flushes the typed page first, then steps. */}
      <button className="button" aria-label="Previous Workshop page" disabled={loading || paginationBasePage <= 1} onMouseDown={(e) => e.preventDefault()} onBlur={commitJumpIfLeavingPager} onClick={() => stepPage(-1)}><ChevronLeft size={15} />Previous</button>
      <PageJump page={displayedPage} totalPages={pagerTotalPages} disabled={loading || !!error} onGo={changePage} value={jumpDraft} onValueChange={setJumpDraft} />
      <button className="button" aria-label="Next Workshop page" disabled={loading || !!error || paginationBasePage >= pagerTotalPages} onMouseDown={(e) => e.preventDefault()} onBlur={commitJumpIfLeavingPager} onClick={() => stepPage(1)}>Next<ChevronRight size={15} /></button>
    </div>}
  </div>;
};

/** "Page [n] of N": type a page number and press Enter (or leave the box) to go there. */
export const PageJump: React.FC<{ page: number; totalPages: number; disabled?: boolean; onGo: (page: number) => void; value?: string; onValueChange?: (next: string) => void }> = ({ page, totalPages, disabled, onGo, value, onValueChange }) => {
  // Render-path positive-page display guard (fetch-guard parity): a
  // 0/negative/fractional/non-finite page prop displays (and resets) as 1.
  const displayPage = typeof page === 'number' && Number.isFinite(page) ? Math.max(1, Math.floor(page)) : 1;
  // Positive/finite total guard: a NaN/Infinity/negative/fractional/
  // non-number totalPages clamps to a usable >= 1 total — never a NaN
  // clamp target (go() would navigate to NaN) or an "of NaN" label.
  const safeTotalPages = typeof totalPages === 'number' && Number.isFinite(totalPages) ? Math.max(1, Math.floor(totalPages)) : 1;
  const [internalDraft, setInternalDraft] = useState(String(displayPage));
  useEffect(() => { if (value === undefined) setInternalDraft(String(displayPage)); }, [displayPage, value]);
  const draft = typeof (value ?? internalDraft) === 'string' ? (value ?? internalDraft) as string : '';
  const setDraft = (next: string) => {
    if (value === undefined) setInternalDraft(next);
    onValueChange?.(next);
  };
  const go = () => {
    const wanted = Math.round(Number(draft));
    if (!draft.trim() || !Number.isFinite(wanted)) { setDraft(String(displayPage)); return; }
    const next = Math.min(safeTotalPages, Math.max(1, wanted));
    setDraft(String(next));
    // Only navigate when the value actually changed from the displayed page:
    // leaving the box (blur) with the same page must not refetch/navigate.
    if (next === displayPage) return;
    onGo(next);
  };
  return <form className="workshop-page-jump" onSubmit={(e) => { e.preventDefault(); go(); }}>
    <label className="workshop-page-label">Page
      <input type="text" inputMode="numeric" aria-label="Workshop page number" value={draft} disabled={disabled}
        size={Math.max(2, String(safeTotalPages).length)}
        onChange={(e) => setDraft(e.target.value.replace(/[^0-9]/g, '').slice(0, 5))}
        onBlur={(e) => {
          // Disabled (loading/error): skip the commit entirely — this blur
          // is our own disable dropping focus, and committing would navigate
          // under an in-flight load. The steppers flush the draft on click.
          if (disabled) return;
          // Tab path: focus moving to the pager's Prev/Next buttons must not
          // blur-commit — the commit's loading state would disable the very
          // button being focused, dropping focus to <body>. Step buttons
          // flush the typed draft themselves (paginationBasePage), so
          // skipping the commit here still steps from the typed page.
          const next = e.relatedTarget as Node | null;
          const pager = e.currentTarget.closest('.workshop-pagination');
          if (next && pager?.contains(next)) return;
          go();
        }}
        onFocus={(e) => e.target.select()} />
      of {safeTotalPages.toLocaleString()}
    </label>
  </form>;
};

/** Largest column count dividing a 30-result page that keeps tiles at least 200 px wide. */
export function columnsFor(width: number): number {
  return [6, 5, 3, 2].find((n) => width / n - 16 >= 200) ?? 1;
}

/** Scrolls the nearest scrolling container so the top of `node` is visible.
 *  Every layout read/write is guarded: a throwing scrollHeight/
 *  clientHeight/getComputedStyle/parentElement/scrollTop/scrollIntoView
 *  on a hostile ancestor degrades that step instead of escaping the
 *  page-change handler. */
function scrollToTop(node: HTMLElement | null) {
  let el: HTMLElement | null = null;
  try { el = node?.parentElement ?? null; } catch { el = null; }
  while (el) {
    let isScroller = false;
    try {
      const scrollHeight: unknown = el.scrollHeight;
      const clientHeight: unknown = el.clientHeight;
      isScroller = typeof scrollHeight === 'number' && Number.isFinite(scrollHeight)
        && typeof clientHeight === 'number' && Number.isFinite(clientHeight)
        && scrollHeight > clientHeight
        && /(auto|scroll)/.test(getComputedStyle(el).overflowY);
    } catch { isScroller = false; }
    if (isScroller) break;
    try { el = el.parentElement; } catch { el = null; break; }
  }
  if (el) {
    try { el.scrollTop = 0; } catch { /* guarded scrollTop write */ }
  } else {
    try { node?.scrollIntoView?.({ block: 'start' }); } catch { /* guarded */ }
  }
}
