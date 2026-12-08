import { invoke, isTauri } from "@tauri-apps/api/core";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { stableListen } from "#lib/shell/stableListen.js";

import type {
  ImageCache,
  SearchCard,
  SearchEvent,
  SearchLearning,
  SearchListing,
  SearchSource,
} from "./generated.js";
import type { SearchPriceSummary } from "./unions.js";

export type {
  ImageCache,
  SearchCard,
  SearchEvent,
  SearchLearning,
  SearchListing,
  SearchOffer,
  SearchSource,
} from "./generated.js";
export type {
  SearchOfferKind,
  SearchPhase,
  SearchPrice,
  SearchPriceSummary,
  SearchSourceStatus,
} from "./unions.js";

type MockListener = (event: SearchEvent) => void;
const mockListeners = new Set<MockListener>();
let mockCurrentCards: SearchCard[] = [];
let mockCurrentSources: SearchSource[] = mockSourceReports();

export async function listenSearch(handler: MockListener): Promise<UnlistenFn> {
  if (!isTauri()) {
    mockListeners.add(handler);
    return () => mockListeners.delete(handler);
  }
  return stableListen<SearchEvent>("search://event", (event) => handler(event.payload));
}

export async function searchStart(query: string, requestId: number): Promise<void> {
  if (isTauri()) {
    await invoke("search_start", { query, requestId });
    return;
  }
  mockSearch(query, requestId);
}

export async function searchBrowse(
  kind: "vehicle" | "map" | "addon",
  fromPage: number,
  requestId: number,
): Promise<SearchEvent> {
  if (isTauri()) {
    return invoke<SearchEvent>("search_browse", { kind, fromPage, requestId });
  }
  const cards = mockCards("карта").map((card) => ({ ...card, kind }));
  const sources = mockDoneSources(cards);
  mockCurrentCards = cards;
  mockCurrentSources = sources;
  return { requestId, phase: "done", cards, sources, error: null };
}

export async function searchRetrySource(
  query: string,
  sourceId: string,
  requestId: number,
): Promise<SearchEvent> {
  if (isTauri()) {
    return invoke<SearchEvent>("search_retry_source", { query, sourceId, requestId });
  }
  const cards = mockCards(query);
  const sources = mockDoneSources(cards);
  mockCurrentCards = cards;
  mockCurrentSources = sources;
  return { requestId, phase: "done", cards, sources, error: null };
}

export async function searchCancel(requestId?: number): Promise<void> {
  if (isTauri()) {
    await invoke("search_cancel", { requestId: requestId ?? null });
  }
}

export async function searchPreview(url: string): Promise<string | null> {
  if (!isTauri()) return null;
  return invoke<string | null>("search_preview", { url });
}

export async function searchPagePreview(
  source: string,
  page: string,
): Promise<string | null> {
  if (!isTauri()) return null;
  return invoke<string | null>("search_page_preview", { source, page });
}

/** Сколько места занимают картинки сайтов и сколько можно. */
export async function imageCacheInfo(): Promise<ImageCache> {
  if (!isTauri()) return { ...mockImageCache };
  return invoke<ImageCache>("image_cache_info");
}

/** Удалить скачанные картинки сайтов: понадобятся — скачаются заново. */
export async function imageCacheClear(): Promise<ImageCache> {
  if (!isTauri()) {
    mockImageCache.bytes = 0;
    return { ...mockImageCache };
  }
  return invoke<ImageCache>("image_cache_clear");
}

const mockImageCache: ImageCache = { bytes: 87 * 1024 * 1024, limitBytes: 300 * 1024 * 1024 };

/** Локальное обучение ранжированию в браузере: та же модель, что и в программе. */
const mockLearning: SearchLearning = { enabled: true, queries: 0, choices: 0 };
const mockLearningChoices = new Map<string, Map<string, number>>();

/** Включено ли локальное обучение ранжированию и сколько запомнено. */
export async function searchLearning(): Promise<SearchLearning> {
  if (!isTauri()) return { ...mockLearning };
  return invoke<SearchLearning>("search_learning");
}

/** Включить или выключить обучение. Выключенное не запоминает новые выборы. */
export async function searchLearningSet(enabled: boolean): Promise<SearchLearning> {
  if (!isTauri()) {
    mockLearning.enabled = enabled;
    return { ...mockLearning };
  }
  return invoke<SearchLearning>("search_learning_set", { enabled });
}

/** Забыть все локальные выборы: порядок снова только по релевантности. */
export async function searchLearningReset(): Promise<SearchLearning> {
  if (!isTauri()) {
    for (const choices of mockLearningChoices.values()) {
      mockLearning.choices -= [...choices.values()].reduce((sum, value) => sum + value, 0);
    }
    mockLearningChoices.clear();
    mockLearning.queries = 0;
    mockLearning.choices = 0;
    return { ...mockLearning };
  }
  return invoke<SearchLearning>("search_learning_reset");
}

/** Человек скачал мод из выдачи: запомнить сайт для этого запроса. */
export async function searchPrefer(query: string, source: string): Promise<void> {
  if (!isTauri()) {
    if (!mockLearning.enabled) return;
    const key = query.trim().toLowerCase().split(/\s+/).join(" ");
    const site = source.trim().toLowerCase();
    if (!key || !site) return;
    const choices = mockLearningChoices.get(key) ?? new Map<string, number>();
    const had = mockLearningChoices.has(key);
    choices.set(site, (choices.get(site) ?? 0) + 1);
    mockLearningChoices.set(key, choices);
    mockLearning.choices += 1;
    if (!had) mockLearning.queries += 1;
    return;
  }
  await invoke("search_prefer", { query, source });
}

/** «Пройти проверку» сайта из поиска: окно открывает выдачу этого сайта. */
export async function searchOpenCheck(source: string, query: string): Promise<boolean> {
  if (!isTauri()) {
    await new Promise((resolve) => setTimeout(resolve, 900));
    if (source === "modland") mockModlandNeedsCheck = false;
    return true;
  }
  return invoke<boolean>("search_open_check", { source, query });
}

export async function searchDecide(
  query: string,
  a: { source: string; sourceId: string },
  b: { source: string; sourceId: string },
  same: boolean,
): Promise<SearchEvent> {
  if (isTauri()) {
    return invoke<SearchEvent>("search_decide", {
      query,
      aSource: a.source,
      aId: a.sourceId,
      bSource: b.source,
      bId: b.sourceId,
      same,
    });
  }
  return mockDecide(query, a, b, same);
}

const TITLES = [
  "BMW M2 G87",
  "Toyota Sienna 2011-2017",
  "Gavril D-Series Offroad",
  "Ibishu Covet Rally",
  "ETK 800-Series Tuned",
  "Карта «Приозерск»",
  "Temporal Anti Aliasing",
  "Dodge Charger SRT",
  "Audi RS6 C7",
  "Ford Mustang GT",
  "Lada Niva 4x4",
  "Bruckell Bastion Police",
] as const;

const SOURCE_NAMES: Record<string, string> = {
  modland: "Modland",
  stmods: "STMods",
  modsgaming: "ModsGaming",
  modhub: "ModHub",
  beamng: "BeamNG (официальный)",
};

let mockModlandNeedsCheck = true;

function mockSourceReports(): SearchSource[] {
  return [
    { id: "modland", displayName: "Modland", status: "ok", count: 0, note: null, pending: true, reach: null },
    { id: "stmods", displayName: "STMods", status: "ok", count: 0, note: null, pending: true, reach: null },
    {
      id: "modsgaming",
      displayName: "ModsGaming",
      status: "ok",
      count: 0,
      note: null,
      pending: true,
      reach: null,
    },
  ];
}

function mockListing(index: number, source: string, title: string): SearchListing {
  const paid = index % 5 === 0 && source === "modland";
  return {
    source,
    sourceId: `${source}-${index}`,
    url: `https://example.org/${source}/${index}`,
    title,
    name: title,
    modVersion: `1.${index % 7}`,
    gameVersion: "0.39.x",
    author: index % 2 === 0 ? "InfnityModding" : "matissator",
    category: index % 3 === 0 ? "Cars" : "Mods",
    sizeBytes: (30 + index * 17) * 1024 * 1024,
    previewUrl: null,
    price: paid ? "paid" : source === "beamng" ? "free" : "unknown",
    offers: paid
      ? [
          {
            kind: "paidLink",
            host: "patreon.com",
            url: "https://www.patreon.com/author",
            fileId: null,
            sizeBytes: null,
          },
        ]
      : [
          {
            kind: "externalHost",
            host: "modsfire",
            url: "https://modsfire.com/demo",
            fileId: "demo",
            sizeBytes: null,
          },
        ],
    publishedAt: null,
    updatedAt: new Date(Date.now() - index * 86_400_000).toISOString(),
    externalId: source === "beamng" ? "MOKU3EJNG" : null,
    installed: index % 6 === 0,
  };
}

function mockCards(query: string): SearchCard[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const titles = TITLES.filter((title) =>
    words.some((word) => title.toLowerCase().includes(word)),
  );
  const chosen = (titles.length > 0 ? titles : TITLES).slice(0, 8);
  return chosen.map((title, index) => {
    const sources = index % 3 === 0 ? ["modland", "stmods"] : ["stmods"];
    const listings = sources.map((source, offset) =>
      mockListing(index * 2 + offset, source, title),
    );
    return {
      id: listings.map((item) => `${item.source}:${item.sourceId}`).sort().join("+"),
      title,
      price: priceSummaryFor(listings),
      possibleSameAs: index === 1 ? [mockCardId(2)] : [],
      relevance: 1 - index * 0.05,
      installed: listings.some((item) => item.installed),
      kind: index % 4 === 3 ? "addon" : index % 5 === 4 ? null : "vehicle",
      listings,
    };
  });
}

function priceSummaryFor(listings: SearchListing[]): SearchPriceSummary {
  const paid = listings.some((item) => item.price === "paid");
  const free = listings.some((item) => item.price === "free");
  if (paid && free) return "mixed";
  if (paid) return "paid";
  if (free) return "free";
  return "unknown";
}

function mockCardId(index: number): string {
  return `stmods:stmods-${index * 2}`;
}

function emitMock(event: SearchEvent): void {
  for (const listener of mockListeners) listener(event);
}

function mockDoneSources(cards: SearchCard[]): SearchSource[] {
  return mockSourceReports().map((source, index) => ({
    ...source,
    pending: false,
    count:
      source.id === "beamng"
        ? 0
        : cards.filter((card) =>
            card.listings.some((listing) => listing.source === source.id),
          ).length,
    status:
      index === 0 && mockModlandNeedsCheck
        ? ("needsHumanCheck" as const)
        : source.status,
    note:
      index === 0 && mockModlandNeedsCheck
        ? "Сайт просит подтвердить, что вы человек."
        : source.note,
  }));
}

function mockSearch(query: string, requestId: number): void {
  const sources = mockSourceReports();
  const cards = mockCards(query);
  window.setTimeout(() => {
    emitMock({ requestId, phase: "partial", cards, sources, error: null });
  }, 260);
  window.setTimeout(() => {
    const reports = mockDoneSources(cards);
    mockCurrentCards = cards;
    mockCurrentSources = reports;
    emitMock({ requestId, phase: "done", cards, sources: reports, error: null });
  }, 720);
}

function mockDecide(
  query: string,
  a: { source: string; sourceId: string },
  b: { source: string; sourceId: string },
  same: boolean,
): SearchEvent {
  let cards = mockCurrentCards.length > 0 ? mockCurrentCards : mockCards(query);
  const cardA = cards.find((card) =>
    card.listings.some(
      (listing) => listing.source === a.source && listing.sourceId === a.sourceId,
    ),
  );
  const cardB = cards.find((card) =>
    card.listings.some(
      (listing) => listing.source === b.source && listing.sourceId === b.sourceId,
    ),
  );
  if (!cardA || !cardB) {
    return { requestId: 0, phase: "regroup", cards, sources: mockCurrentSources, error: null };
  }
  if (same) {
    const listings = [...cardA.listings];
    for (const listing of cardB.listings) {
      if (!listings.some((item) => item.source === listing.source)) {
        listings.push(listing);
      }
    }
    const merged: SearchCard = {
      ...cardA,
      id: listings.map((item) => `${item.source}:${item.sourceId}`).sort().join("+"),
      listings,
      price: priceSummaryFor(listings),
      installed: listings.some((item) => item.installed),
      possibleSameAs: cardA.possibleSameAs.filter((id) => id !== cardB.id),
    };
    cards = cards
      .filter((card) => card.id !== cardB.id)
      .map((card) => card.id === cardA.id ? merged : card);
  } else {
    cards = cards.map((card) => {
      if (card.id === cardA.id) {
        return { ...card, possibleSameAs: card.possibleSameAs.filter((id) => id !== cardB.id) };
      }
      if (card.id === cardB.id) {
        return { ...card, possibleSameAs: card.possibleSameAs.filter((id) => id !== cardA.id) };
      }
      return card;
    });
  }
  mockCurrentCards = cards;
  return { requestId: 0, phase: "regroup", cards, sources: mockCurrentSources, error: null };
}

export function sourceName(id: string): string {
  return SOURCE_NAMES[id] ?? id;
}
