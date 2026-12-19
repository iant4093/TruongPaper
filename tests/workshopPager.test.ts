import { expect, it } from 'vitest';
import { WorkshopPager, WORKSHOP_PAGE_SIZE } from '../src/lib/workshopPager';
import type { WorkshopBrowsePage, WorkshopBrowseQuery } from '../src/types/ipc';

const base: WorkshopBrowseQuery = { search: '', sort: 'trending', page: 1, days: 7, tags: [] };
const result = (id: string) => ({
  workshopId: id,
  title: id,
  author: '',
  subscribers: 0,
  rating: 0,
  tags: [],
  previewUrl: '',
  description: '',
  fileSizeBytes: 0,
  timeUpdated: 0,
});
/** Steam pages of 27-30 results, as when it leaves out results guests can't see. */
function fakeSteam(totalPages: number, sizes = [28, 30, 27, 29]) {
  const requested: number[] = [];
  const fetch = async (q: WorkshopBrowseQuery): Promise<WorkshopBrowsePage> => {
    requested.push(q.page);
    const size = sizes[(q.page - 1) % sizes.length];
    return {
      page: q.page,
      totalPages,
      totalItems: totalPages * 30,
      tagGroups: [],
      items: Array.from({ length: size }, (_, i) => result(`${q.page}-${i}`)),
    };
  };
  return { fetch, requested };
}

it('hands out exactly 30 results a page from short Steam pages, without gaps or repeats', async () => {
  const steam = fakeSteam(6);
  const pager = new WorkshopPager(steam.fetch);
  const ids: string[] = [];
  for (let page = 1; ; page++) {
    const got = await pager.load({ ...base, page });
    ids.push(...got.items.map((i) => i.workshopId));
    if (page >= got.totalPages) {
      expect(got.items.length).toBeLessThanOrEqual(WORKSHOP_PAGE_SIZE);
      break;
    }
    expect(got.items).toHaveLength(WORKSHOP_PAGE_SIZE);
  }
  expect(ids).toHaveLength(28 + 30 + 27 + 29 + 28 + 30);
  expect(new Set(ids).size).toBe(ids.length);
  expect(steam.requested).toEqual([1, 2, 3, 4, 5, 6]);
});

it('goes back to a page already seen without asking Steam again', async () => {
  const steam = fakeSteam(50);
  const pager = new WorkshopPager(steam.fetch);
  const first = await pager.load(base);
  await pager.load({ ...base, page: 2 });
  const count = steam.requested.length;
  expect((await pager.load(base)).items).toEqual(first.items);
  expect(steam.requested).toHaveLength(count);
});

it('starts at the matching Steam page for a far jump, and over for new filters', async () => {
  const steam = fakeSteam(1000);
  const pager = new WorkshopPager(steam.fetch);
  await pager.load(base);
  const far = await pager.load({ ...base, page: 400 });
  expect(far.items).toHaveLength(30);
  expect(far.items[0].workshopId).toBe('400-0');
  const before = await pager.load({ ...base, page: 399 });
  expect(before.items[0].workshopId).toBe('399-0');
  const searched = await pager.load({ ...base, search: 'lake' });
  expect(searched.items[0].workshopId).toBe('1-0');
});

it('skips a result Steam repeats on the next page', async () => {
  const pager = new WorkshopPager(async (q) => ({
    page: q.page,
    totalPages: 2,
    totalItems: 40,
    tagGroups: [],
    items:
      q.page === 1
        ? Array.from({ length: 20 }, (_, i) => result(`a${i}`))
        : [result('a19'), ...Array.from({ length: 20 }, (_, i) => result(`b${i}`))],
  }));
  const got = await pager.load(base);
  expect(got.items.map((i) => i.workshopId).filter((id) => id === 'a19')).toHaveLength(1);
  expect(got.items).toHaveLength(30);
});

it('drops a reply to a request that newer filters replaced', async () => {
  let release!: () => void;
  const gate = new Promise<void>((r) => {
    release = r;
  });
  const pager = new WorkshopPager(async (q) => {
    if (q.search === 'old') await gate;
    return {
      page: q.page,
      totalPages: 1,
      totalItems: 1,
      tagGroups: [],
      items: [result(q.search || 'new')],
    };
  });
  const old = pager.load({ ...base, search: 'old' });
  const fresh = await pager.load({ ...base, search: 'new' });
  release();
  await expect(old).rejects.toThrow();
  expect(fresh.items[0].workshopId).toBe('new');
  expect((await pager.load({ ...base, search: 'new' })).items.map((i) => i.workshopId)).toEqual([
    'new',
  ]);
});
