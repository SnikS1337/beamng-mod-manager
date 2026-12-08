// @vitest-environment jsdom
import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SearchCard, SearchEvent, SearchListing } from "#lib/ipc/search.js";
import SearchPage from "./+page.svelte";

const ipc = vi.hoisted(() => ({
  listenSearch: vi.fn(),
  searchStart: vi.fn(),
  searchPrefer: vi.fn(),
  downloadOpen: vi.fn(),
  openExternal: vi.fn(),
  libraryLoad: vi.fn(),
}));

vi.mock("#lib/ipc/search.js", async (importOriginal) => ({
  ...(await importOriginal<typeof import("#lib/ipc/search.js")>()),
  listenSearch: ipc.listenSearch,
  searchStart: ipc.searchStart,
  searchPrefer: ipc.searchPrefer,
}));
vi.mock("#lib/ipc/download.js", async (importOriginal) => ({
  ...(await importOriginal<typeof import("#lib/ipc/download.js")>()),
  downloadOpen: ipc.downloadOpen,
}));
vi.mock("#lib/shell/openExternal.js", () => ({ openExternal: ipc.openExternal }));
vi.mock("#lib/ipc/library.js", async (importOriginal) => ({
  ...(await importOriginal<typeof import("#lib/ipc/library.js")>()),
  libraryLoad: ipc.libraryLoad,
}));
vi.mock("$app/state", () => ({ page: { url: new URL("http://localhost/search") } }));

function listing(patch: Partial<SearchListing> = {}): SearchListing {
  return {
    source: "modhub",
    sourceId: "bmw-m8-cs",
    url: "https://www.modhub.us/beamng-drive-mods/bmw-m8-cs-039",
    title: "BMW M8 CS 0.39",
    name: "BMW M8 CS",
    modVersion: null,
    gameVersion: "0.39",
    author: "CarPay",
    category: "Cars",
    sizeBytes: 1234,
    previewUrl: null,
    price: "unknown",
    offers: [],
    publishedAt: null,
    updatedAt: null,
    externalId: null,
    installed: false,
    ...patch,
  };
}

function card(item: SearchListing): SearchCard {
  return {
    id: "modhub:bmw-m8-cs",
    title: "BMW M8 CS",
    price: item.price === "paid" ? "paid" : item.price,
    possibleSameAs: [],
    relevance: 1,
    installed: false,
    kind: "vehicle",
    listings: [item],
  };
}

const apps: ReturnType<typeof mount>[] = [];

async function show(item: SearchListing): Promise<void> {
  const target = document.createElement("div");
  document.body.append(target);
  apps.push(mount(SearchPage, { target }));
  await tick();
  await vi.waitFor(() => expect(ipc.listenSearch).toHaveBeenCalled());
  const handler = ipc.listenSearch.mock.calls[0][0] as (event: SearchEvent) => void;
  handler({ requestId: 0, phase: "done", cards: [card(item)], sources: [], error: null });
  await tick();
}

/** Начать поиск и показать его результат — для проверки записи выбора сайта. */
async function showSearched(item: SearchListing, query = "bmw m8"): Promise<void> {
  const target = document.createElement("div");
  document.body.append(target);
  apps.push(mount(SearchPage, { target }));
  await tick();
  await vi.waitFor(() => expect(ipc.listenSearch).toHaveBeenCalled());
  const input = document.querySelector("input") as HTMLInputElement;
  input.value = query;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  document
    .querySelector("form")!
    .dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  await vi.waitFor(() => expect(ipc.searchStart).toHaveBeenCalled());
  const handler = ipc.listenSearch.mock.calls[0][0] as (event: SearchEvent) => void;
  handler({ requestId: 1, phase: "done", cards: [card(item)], sources: [], error: null });
  await tick();
}

function button(text: string): HTMLButtonElement | undefined {
  return Array.from(document.querySelectorAll("button")).find(
    (item) => item.textContent?.trim() === text,
  );
}

beforeEach(() => {
  for (const mock of Object.values(ipc)) mock.mockReset();
  localStorage.clear();
  document.body.replaceChildren();
  ipc.listenSearch.mockResolvedValue(() => {});
  ipc.searchStart.mockResolvedValue(undefined);
  ipc.searchPrefer.mockResolvedValue(undefined);
  ipc.downloadOpen.mockResolvedValue(undefined);
  ipc.openExternal.mockResolvedValue(undefined);
  ipc.libraryLoad.mockResolvedValue({ gameVersion: null, mods: [] });
});

afterEach(() => {
  for (const app of apps.splice(0)) unmount(app);
  document.body.replaceChildren();
});

describe("действия выдачи поиска", () => {
  it("бесплатное объявление без оффера открывает окно с origin", async () => {
    const item = listing();
    await show(item);

    expect(button("Скачать")).toBeDefined();
    button("Скачать")!.click();
    await vi.waitFor(() => expect(ipc.downloadOpen).toHaveBeenCalledOnce());
    expect(ipc.downloadOpen).toHaveBeenCalledWith({
      modName: "BMW M8 CS",
      installedVersion: null,
      latestVersion: null,
      pageUrl: item.url,
      previewUrl: null,
      role: "vehicle",
      origin: {
        source: "modhub",
        sourceId: "bmw-m8-cs",
        cardId: "modhub:bmw-m8-cs",
        pageUrl: item.url,
        offerUrl: null,
        offerHost: null,
        fileId: null,
        expectedFileName: null,
        expectedSizeBytes: 1234,
      },
    });
  });

  it("платное объявление ведёт к автору и не скачивается", async () => {
    const paidUrl = "https://www.patreon.com/author";
    await show(listing({
      price: "paid",
      offers: [
        { kind: "paidLink", host: "patreon.com", url: paidUrl, fileId: null, sizeBytes: null },
        { kind: "externalHost", host: "mods.to", url: "https://mods.to/free-mirror", fileId: null, sizeBytes: null },
      ],
    }));

    expect(button("Скачать")).toBeUndefined();
    button("Купить у автора")!.click();
    await vi.waitFor(() => expect(ipc.openExternal).toHaveBeenCalledWith(paidUrl));
    expect(ipc.downloadOpen).not.toHaveBeenCalled();
  });

  it("платное объявление без offers ведёт на страницу объявления", async () => {
    const item = listing({ price: "paid", offers: [] });
    await show(item);

    expect(button("Скачать")).toBeUndefined();
    button("Купить у автора")!.click();
    await vi.waitFor(() => expect(ipc.openExternal).toHaveBeenCalledWith(item.url));
    expect(ipc.downloadOpen).not.toHaveBeenCalled();
  });

  it("платное объявление только с зеркалом ведёт на страницу, а не на зеркало", async () => {
    const item = listing({
      price: "paid",
      offers: [
        { kind: "externalHost", host: "mods.to", url: "https://mods.to/free-mirror", fileId: null, sizeBytes: null },
      ],
    });
    await show(item);

    expect(button("Скачать")).toBeUndefined();
    button("Купить у автора")!.click();
    await vi.waitFor(() => expect(ipc.openExternal).toHaveBeenCalledWith(item.url));
    expect(ipc.openExternal).not.toHaveBeenCalledWith("https://mods.to/free-mirror");
    expect(ipc.downloadOpen).not.toHaveBeenCalled();
  });

  it("ошибка окна открывает страницу объявления, а не offer.url", async () => {
    const item = listing({
      price: "free",
      offers: [{
        kind: "externalHost",
        host: "mods.to",
        url: "https://mods.to/download/425874",
        fileId: "425874",
        sizeBytes: null,
      }],
    });
    ipc.downloadOpen.mockRejectedValueOnce(new Error("нет окна"));
    await show(item);

    button("Скачать")!.click();
    await vi.waitFor(() => expect(ipc.openExternal).toHaveBeenCalledWith(item.url));
    expect(ipc.openExternal).not.toHaveBeenCalledWith("https://mods.to/download/425874");
  });

  it("удачная загрузка запоминает сайт для запроса", async () => {
    const item = listing();
    await showSearched(item, "bmw m8");

    button("Скачать")!.click();
    await vi.waitFor(() => expect(ipc.searchPrefer).toHaveBeenCalledWith("bmw m8", "modhub"));
  });

  it("неудачное открытие окна не записывает выбор сайта", async () => {
    const item = listing();
    ipc.downloadOpen.mockRejectedValueOnce(new Error("нет окна"));
    await showSearched(item, "bmw m8");

    button("Скачать")!.click();
    await vi.waitFor(() => expect(ipc.openExternal).toHaveBeenCalled());
    expect(ipc.searchPrefer).not.toHaveBeenCalled();
  });
});
