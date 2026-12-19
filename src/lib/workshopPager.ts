import type { WorkshopBrowseItem, WorkshopBrowsePage, WorkshopBrowseQuery } from '../types/ipc';

type WorkshopTagGroup = WorkshopBrowsePage['tagGroups'][number];

/** Results on every Workshop page. 30 splits evenly into 6, 5, 3 or 2 columns. */
export const WORKSHOP_PAGE_SIZE = 30;
/** Highest page Steam serves. */
const STEAM_MAX_PAGE = 1000;
/** Steam pages read for one page at most, in case Steam keeps sending near-empty pages. */
const MAX_FETCHES_PER_PAGE = 4;

type FetchSteamPage = (query: WorkshopBrowseQuery) => Promise<WorkshopBrowsePage>;

/**
 * Steam asks for 30 results a page but leaves out the ones guests can't see, so its pages
 * hold 27 to 30. This pager reads Steam pages in order into one list and hands out exactly
 * 30 results a page (only the very last page can be shorter), reading the next Steam page
 * ahead of time so Next is instant. Jumping far away starts a new list at that Steam page.
 */
export class WorkshopPager {
  private key = '';
  private items: WorkshopBrowseItem[] = [];
  private seen = new Set<string>();
  private firstPage = 1;
  private nextSteamPage = 1;
  private steamTotalPages = 1;
  private totalItems = 0;
  private tagGroups: WorkshopTagGroup[] = [];
  private exhausted = false;
  private generation = 0;
  private inflight: Promise<void> | null = null;

  /** `onItems` gets each batch of newly read results, e.g. to warm their thumbnails. */
  constructor(
    private readonly fetchSteamPage: FetchSteamPage,
    private readonly onItems?: (items: WorkshopBrowseItem[]) => void,
  ) {}

  async load(query: WorkshopBrowseQuery): Promise<WorkshopBrowsePage> {
    const { page, ...filters } = query;
    const key = JSON.stringify(filters);
    let offset = (page - this.firstPage) * WORKSHOP_PAGE_SIZE;
    // Within reach of what is already read: keep reading in order. Anywhere else: start over there.
    if (key !== this.key || offset < 0 || offset > this.items.length + WORKSHOP_PAGE_SIZE * 2) {
      this.reset(key, page);
      offset = 0;
    }
    const generation = this.generation;
    for (
      let n = 0;
      this.items.length < offset + WORKSHOP_PAGE_SIZE &&
      this.canReadMore() &&
      n < MAX_FETCHES_PER_PAGE;
      n++
    ) {
      await this.readNext(filters);
      if (generation !== this.generation)
        throw new Error('A newer Workshop request replaced this one');
    }
    const items = this.items.slice(offset, offset + WORKSHOP_PAGE_SIZE);
    // Read the next Steam page now, so the next page is ready when it is opened.
    if (this.items.length < offset + WORKSHOP_PAGE_SIZE * 2 && this.canReadMore()) {
      this.readNext(filters).catch(() => {
        /* the next load reads it again and shows the error */
      });
    }
    const lastPage = this.exhausted
      ? this.firstPage + Math.max(1, Math.ceil(this.items.length / WORKSHOP_PAGE_SIZE)) - 1
      : Math.max(page, this.steamTotalPages);
    return {
      items,
      page,
      totalPages: Math.max(page, lastPage),
      totalItems: this.totalItems,
      tagGroups: this.tagGroups,
    };
  }

  private reset(key: string, page: number) {
    this.key = key;
    this.items = [];
    this.seen = new Set();
    this.firstPage = page;
    this.nextSteamPage = Math.min(page, STEAM_MAX_PAGE);
    this.exhausted = false;
    this.inflight = null;
    this.generation++;
  }

  private canReadMore() {
    return !this.exhausted && this.nextSteamPage <= STEAM_MAX_PAGE;
  }

  private readNext(filters: Omit<WorkshopBrowseQuery, 'page'>): Promise<void> {
    if (this.inflight) return this.inflight;
    const generation = this.generation;
    const steamPage = this.nextSteamPage;
    const request = this.fetchSteamPage({ ...filters, page: steamPage })
      .then((result) => {
        if (generation !== this.generation) return;
        const added: WorkshopBrowseItem[] = [];
        for (const item of result.items) {
          if (this.seen.has(item.workshopId)) continue; // Steam's order can shift between requests.
          this.seen.add(item.workshopId);
          added.push(item);
        }
        this.items.push(...added);
        if (added.length) this.onItems?.(added);
        this.nextSteamPage = steamPage + 1;
        this.steamTotalPages = result.totalPages;
        this.totalItems = result.totalItems;
        if (result.tagGroups.length) this.tagGroups = result.tagGroups;
        if (steamPage >= result.totalPages) this.exhausted = true;
      })
      .finally(() => {
        if (this.inflight === request) this.inflight = null;
      });
    this.inflight = request;
    return request;
  }
}

/**
 * Loads and decodes images so they show at once when their tiles appear. Waits at most
 * `timeoutMs`, so one slow image can't hold the page back. Does nothing where images
 * can't be decoded ahead (tests).
 */
export function preloadImages(urls: string[], timeoutMs: number): Promise<void> {
  if (
    typeof Image === 'undefined' ||
    typeof HTMLImageElement === 'undefined' ||
    !('decode' in HTMLImageElement.prototype)
  ) {
    return Promise.resolve();
  }
  const loads = urls.filter(Boolean).map((url) => {
    const img = new Image();
    img.decoding = 'async';
    img.src = url;
    return img.decode().catch(() => undefined);
  });
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<void>((done) => {
    timer = setTimeout(done, timeoutMs);
  });
  return Promise.race([Promise.all(loads).then(() => undefined), timeout]).finally(() =>
    clearTimeout(timer),
  );
}
