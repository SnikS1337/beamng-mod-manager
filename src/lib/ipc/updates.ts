import { invoke, isTauri } from "@tauri-apps/api/core";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { stableListen } from "#lib/shell/stableListen.js";

import type {
  FindPageResult,
  PageSuggestion,
  PageVerification,
  UpdateFinding,
  UpdateSource,
  UpdatesEvent,
  UpdatesSnapshot,
} from "./generated.js";

export type {
  FindPageResult,
  LostPage,
  SiteDown,
  UpdateAlternative,
  PageMatch,
  PageSuggestion,
  PageVerification,
  UpdateFinding,
  UpdateProgress,
  UpdateSite,
  UpdateSource,
  UpdatesEvent,
  UpdatesSnapshot,
} from "./generated.js";
export type { UpdateStatusText } from "./unions.js";

type Listener = (event: UpdatesEvent) => void;
const listeners = new Set<Listener>();
let mockSnapshot: UpdatesSnapshot = mockInitial();
let mockModlandNeedsCheck = true;
let mockModsfireNeedsCheck = true;
let mockSources: UpdateSource[] = mockSourceReports();
const mockUnfollowed: UpdateFinding[] = [];

function mockInitial(): UpdatesSnapshot {
  return {
    coverage: { mods: 12, tracked: 9, withoutPage: 2, declined: 1 },
    lost: [
      {
        modId: "mock-lost",
        modName: "Gavril Roamer Classic",
        source: "stmods",
        url: "https://stmods.org/beamng_drive/mods/roamer_classic/",
        previewUrl: null,
        role: "vehicle",
      },
    ],
    findings: [
      {
        modId: "mock-1",
        modName: "BMW M2 G87",
        source: "stmods",
        status: "likely",
        installedVersion: "1.0",
        latestVersion: "1.5",
        url: "https://stmods.org/beamng_drive/mods/bmw_m2_g87/",
        dismissed: false,
        previewUrl: null,
        role: "vehicle",
        installedSize: 142 * 1024 * 1024,
        latestSize: 151 * 1024 * 1024,
        noticedAt: new Date(Date.now() - 2 * 86400000).toISOString(),
        authorVersion: null,
        fileVerdict: null,
        fileName: null,
        fileVersion: null,
        fileGone: false,
        siteDown: null,
        alternatives: [],
      },
      {
        modId: "mock-2",
        modName: "Toyota Sienna 2011-2017",
        source: "modsgaming",
        status: "possible",
        installedVersion: "2.0",
        latestVersion: "2.2",
        url: "https://modsgaming.ru/load/beamng_drive/mashiny/38-1-0-160200",
        dismissed: false,
        previewUrl: null,
        role: "vehicle",
        installedSize: 410 * 1024 * 1024,
        latestSize: 438 * 1024 * 1024,
        noticedAt: new Date(Date.now() - 21 * 86400000).toISOString(),
        authorVersion: null,
        fileVerdict: null,
        fileName: null,
        fileVersion: null,
        fileGone: false,
        siteDown: null,
        alternatives: [],
      },
      {
        modId: "mock-3",
        modName: "Карта «Приозерск»",
        source: "modland",
        status: "likely",
        installedVersion: null,
        latestVersion: "0.1",
        url: "https://www.modland.net/beamng.drive-mods/maps/karta-priozersk.html",
        dismissed: false,
        previewUrl: null,
        role: "map",
        installedSize: null,
        latestSize: null,
        noticedAt: null,
        authorVersion: null,
        fileVerdict: null,
        fileName: null,
        fileVersion: null,
        fileGone: false,
        siteDown: {
          note: "Не открывается из вашей сети: соединение обрывается, а другие сайты отвечают — похоже на блокировку. Попробуйте VPN.",
          reach: "reset",
        },
        alternatives: [
          {
            source: "stmods",
            url: "https://stmods.org/beamng_drive/maps/priozersk/",
            latestVersion: "0.1",
          },
        ],
      },
    ],
    hidden: [
      {
        modId: "mock-4",
        modName: "Gavril D-Series Offroad",
        source: "stmods",
        status: "possible",
        installedVersion: "0.9",
        latestVersion: "1.0",
        url: "https://stmods.org/beamng_drive/mods/gavril/",
        dismissed: true,
        previewUrl: null,
        role: "vehicle",
        installedSize: null,
        latestSize: null,
        noticedAt: null,
        authorVersion: null,
        fileVerdict: null,
        fileName: null,
        fileVersion: null,
        fileGone: false,
        siteDown: null,
        alternatives: [],
      },
    ],
    suggestions: [
      {
        modId: "mock-5",
        modName: "Audi RS6 C7",
        source: "stmods",
        sourceId: "audi-rs6",
        url: "https://stmods.org/beamng_drive/mods/audi_rs6_c7/",
      },
    ],
    sites: [
      { id: "modland", displayName: "Modland", status: "human_check", tracked: 2, lastChecked: null, note: null },
      { id: "modsfire", displayName: "ModsFire", status: "human_check", tracked: 1, lastChecked: null, note: null },
      { id: "modsgaming", displayName: "ModsGaming", status: "ok", tracked: 5, lastChecked: null, note: null },
      { id: "stmods", displayName: "STMods", status: "ok", tracked: 9, lastChecked: null, note: null },
      { id: "beamng", displayName: "Репозиторий BeamNG", status: "ok", tracked: 0, lastChecked: null, note: null },
    ],
    lastChecked: new Date(Date.now() - 40 * 60000).toISOString(),
  };
}

function mockSourceReports(): UpdateSource[] {
  return [
    {
      id: "modland",
      displayName: "Modland",
      status: mockModlandNeedsCheck ? "needsHumanCheck" : "ok",
      cardsFetched: mockModlandNeedsCheck ? 0 : 12,
      feedPagesFetched: mockModlandNeedsCheck ? 0 : 3,
      postponed: 0,
      missing: 0,
      unreadable: 0,
      layoutChanged: false,
      note: mockModlandNeedsCheck ? "Сайт просит подтвердить, что вы человек." : null,
      reach: null,
    },
    {
      id: "modsfire",
      displayName: "ModsFire",
      status: mockModsfireNeedsCheck ? "needsHumanCheck" : "ok",
      cardsFetched: 0,
      feedPagesFetched: 0,
      postponed: 0,
      missing: 0,
      unreadable: 0,
      layoutChanged: false,
      note: mockModsfireNeedsCheck ? "Сайт просит подтвердить, что вы человек." : null,
      reach: null,
    },
    {
      id: "stmods",
      displayName: "STMods",
      status: "ok",
      cardsFetched: 8,
      feedPagesFetched: 2,
      postponed: 0,
      missing: 1,
      unreadable: 0,
      layoutChanged: false,
      note: null,
      reach: null,
    },
    {
      id: "modsgaming",
      displayName: "ModsGaming",
      status: "ok",
      cardsFetched: 9,
      feedPagesFetched: 2,
      postponed: 0,
      missing: 0,
      unreadable: 0,
      layoutChanged: false,
      note: null,
      reach: null,
    },
    {
      id: "beamng",
      displayName: "BeamNG (официальный)",
      status: "ok",
      cardsFetched: 5,
      feedPagesFetched: 1,
      postponed: 0,
      missing: 0,
      unreadable: 0,
      layoutChanged: false,
      note: null,
      reach: null,
    },
  ];
}

function emit(event: UpdatesEvent): void {
  for (const listener of listeners) listener(event);
}

export async function listenUpdates(handler: Listener): Promise<UnlistenFn> {
  if (!isTauri()) {
    listeners.add(handler);
    return () => listeners.delete(handler);
  }
  return stableListen<UpdatesEvent>("updates://event", (event) => handler(event.payload));
}

export async function updatesSnapshot(): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_snapshot");
  return clone(mockSnapshot);
}

/**
 * Проверка обновлений. `only` — проверить один сайт (после прохождения его проверки
 * «вы человек?»), остальные не трогать.
 */
export async function updatesStart(force: boolean, requestId: number, only?: string): Promise<void> {
  if (isTauri()) {
    await invoke("updates_start", { force, requestId, only: only ?? null });
    return;
  }
  mockStart(requestId, only);
}

export async function updatesCancel(): Promise<void> {
  if (isTauri()) await invoke("updates_cancel");
}

export async function updatesRetrySource(source: string, requestId: number): Promise<void> {
  if (isTauri()) {
    await invoke("updates_retry_source", { source, requestId });
    return;
  }
  mockStart(requestId);
}

export async function updatesCheckMod(modId: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_check_mod", { modId });
  return clone(mockSnapshot);
}

/** Сайт обновления не открывается: ищем мод на других сайтах и сразу их смотрим. */
export async function updatesFindFallback(modId: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_find_fallback", { modId });
  return clone(mockSnapshot);
}

export async function updatesDeclineMod(modId: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_decline_mod", { modId });
  return clone(mockSnapshot);
}

export async function updatesUndoDecline(modId: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_undo_decline", { modId });
  return clone(mockSnapshot);
}

export async function updatesResumeMod(modId: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_resume_mod", { modId });
  return clone(mockSnapshot);
}

export async function updatesDismiss(modId: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_dismiss", { modId });
  const finding = mockSnapshot.findings.find((item) => item.modId === modId);
  if (finding) {
    mockSnapshot.findings = mockSnapshot.findings.filter((item) => item.modId !== modId);
    mockSnapshot.hidden = [...mockSnapshot.hidden, { ...finding, dismissed: true }];
  }
  return clone(mockSnapshot);
}

export async function updatesRestore(modId: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_restore", { modId });
  const finding = mockSnapshot.hidden.find((item) => item.modId === modId);
  if (finding) {
    mockSnapshot.hidden = mockSnapshot.hidden.filter((item) => item.modId !== modId);
    mockSnapshot.findings = [...mockSnapshot.findings, { ...finding, dismissed: false }];
  }
  return clone(mockSnapshot);
}

export async function updatesFindPages(requestId: number): Promise<void> {
  if (isTauri()) {
    await invoke("updates_find_pages", { requestId });
    return;
  }
  window.setTimeout(() => {
    emit({
      ...clone(mockSnapshot),
      requestId,
      phase: "pages",
      progress: null,
      sources: mockSources,
      newCount: 0,
      upToDate: 0,
      requests: 6,
      cancelled: false,
      stoppedByTime: false,
      followed: 0,
      error: null,
    });
  }, 500);
}

/** Найти страницу одного мода, не дожидаясь 14-дневной паузы. */
export async function updatesFindPage(modId: string): Promise<FindPageResult> {
  if (isTauri()) return invoke<FindPageResult>("updates_find_page", { modId });
  return { snapshot: clone(mockSnapshot), skippedSites: ["Modland"] };
}

/** Открыть страницу и поискать её же на других сайтах — без привязки. */
export async function updatesVerifyPage(modId: string): Promise<PageVerification> {
  if (isTauri()) return invoke<PageVerification>("updates_verify_page", { modId });
  return {
    pageSource: "stmods",
    pageTitle: "Проверочная страница",
    pageUrl: "https://stmods.org/",
    pageSize: null,
    matches: [],
  };
}

export async function updatesConfirmPage(modId: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_confirm_page", { modId });
  mockSnapshot.suggestions = mockSnapshot.suggestions.filter((item) => item.modId !== modId);
  return clone(mockSnapshot);
}

export async function updatesRejectPage(modId: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_reject_page", { modId });
  mockSnapshot.suggestions = mockSnapshot.suggestions.filter((item) => item.modId !== modId);
  return clone(mockSnapshot);
}

export async function updatesUndoPage(suggestion: PageSuggestion): Promise<UpdatesSnapshot> {
  if (isTauri()) {
    return invoke<UpdatesSnapshot>("updates_undo_page", {
      modId: suggestion.modId,
      source: suggestion.source,
      sourceId: suggestion.sourceId,
      url: suggestion.url,
    });
  }
  if (!mockSnapshot.suggestions.some((item) => item.modId === suggestion.modId)) {
    mockSnapshot.suggestions = [...mockSnapshot.suggestions, suggestion];
  }
  return clone(mockSnapshot);
}

/** «Это другой мод» для страницы, за которой программа уже следит. */
export async function updatesUnfollow(modId: string, source: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_unfollow", { modId, source });
  const index = mockSnapshot.findings.findIndex(
    (item) => item.modId === modId && item.source === source,
  );
  if (index < 0) throw new Error("Программа не следит за этой страницей.");
  mockUnfollowed.push(mockSnapshot.findings[index]);
  mockSnapshot.findings = mockSnapshot.findings.filter((_, at) => at !== index);
  return clone(mockSnapshot);
}

/** «Страница пропала»: перестать следить; `searchAgain` — разрешить искать новую сразу. */
export async function updatesForgetLost(
  modId: string,
  source: string,
  searchAgain: boolean,
): Promise<UpdatesSnapshot> {
  if (isTauri()) {
    return invoke<UpdatesSnapshot>("updates_forget_lost", { modId, source, searchAgain });
  }
  const lost = mockSnapshot.lost ?? [];
  const page = lost.find((item) => item.modId === modId && item.source === source);
  if (!page) throw new Error("Программа не следит за этой страницей.");
  mockSnapshot.lost = lost.filter((item) => item !== page);
  return clone(mockSnapshot);
}

/** «Отменить» после «Это другой мод». */
export async function updatesRefollow(modId: string, source: string): Promise<UpdatesSnapshot> {
  if (isTauri()) return invoke<UpdatesSnapshot>("updates_refollow", { modId, source });
  const index = mockUnfollowed.findIndex((item) => item.modId === modId && item.source === source);
  if (index < 0) throw new Error("Вернуть уже нечего.");
  const [finding] = mockUnfollowed.splice(index, 1);
  mockSnapshot.findings = [...mockSnapshot.findings, finding];
  return clone(mockSnapshot);
}

/** Сайты за Cloudflare: проверку «вы человек?» проходит человек в отдельном окне. */
export const CHECK_SITES: Record<string, string> = {
  modland: "Modland",
  modhub: "ModHub",
  modsfire: "ModsFire",
};

function mockCheckPassed(source: string): boolean {
  const id = source.toLowerCase();
  if (!Object.hasOwn(CHECK_SITES, id)) {
    throw new Error("Этот сайт не просит проверку.");
  }
  if (id === "modland") mockModlandNeedsCheck = false;
  if (id === "modsfire") mockModsfireNeedsCheck = false;
  // Сайт пустил — и в сохранённом состоянии он больше не «просит проверку».
  mockSnapshot.sites = mockSnapshot.sites?.map((site) =>
    site.id === id && site.status === "human_check" ? { ...site, status: "ok", note: null } : site,
  );
  mockSources = mockSources.map((item) =>
    item.id === id
      ? { ...item, status: "ok", cardsFetched: 12, feedPagesFetched: 3, note: null }
      : item,
  );
  return true;
}

/** «Пройти проверку» сайта. `true` — скрытый браузер подтвердил доступ. */
export async function updatesOpenCheck(source: string): Promise<boolean> {
  if (isTauri()) return invoke<boolean>("updates_open_check", { source });
  await new Promise((resolve) => setTimeout(resolve, 900));
  return mockCheckPassed(source);
}

/** Повторить скрытую проверку после «я прошёл», не открывая ещё одно окно. */
export async function updatesConfirmCheck(source: string): Promise<boolean> {
  if (isTauri()) return invoke<boolean>("updates_confirm_check", { source });
  return mockCheckPassed(source);
}

/** Какой сайт просит проверку по адресу страницы: для «Указать страницу». */
export function checkSiteOf(url: string): string {
  try {
    const host = new URL(url).hostname.toLowerCase();
    if (host === "modhub.us" || host.endsWith(".modhub.us")) return "modhub";
    if (host === "modsfire.com" || host.endsWith(".modsfire.com")) return "modsfire";
  } catch {
    // Адрес ещё не дописан — по умолчанию Modland, как раньше.
  }
  return "modland";
}

function mockStart(requestId: number, only?: string): void {
  // Сайты идут параллельно и заканчивают каждый в своё время — как в настоящей проверке.
  const sites = (mockSnapshot.sites ?? [])
    .filter((site) => site.status !== "off" && (only === undefined || site.id === only))
    .map((site) => site.id);
  const steps: { source: string; stage: string; done: number; total: number }[] = [];
  for (let round = 0; round < 4; round += 1) {
    sites.forEach((source, index) => {
      if (round <= index + 1) {
        steps.push(
          round < 2
            ? { source, stage: "лента", done: round, total: 2 }
            : { source, stage: "карточки", done: round - 2, total: 3 },
        );
      } else if (round === index + 2) {
        const stage = source === "modland" && mockModlandNeedsCheck ? "сайт не открылся" : "сайт проверен";
        steps.push({ source, stage, done: 1, total: 1 });
      }
    });
  }
  sites.forEach((source) => {
    if (!steps.some((step) => step.source === source && step.stage.startsWith("сайт "))) {
      steps.push({ source, stage: "сайт проверен", done: 1, total: 1 });
    }
  });
  steps.forEach((progress, index) => {
    window.setTimeout(
      () =>
        emit({
          ...clone(mockSnapshot),
          requestId,
          phase: "progress",
          progress,
          sources: [],
          newCount: 0,
          upToDate: 0,
          requests: index,
          cancelled: false,
          stoppedByTime: false,
          followed: 0,
          error: null,
        }),
      200 + index * 180,
    );
  });
  window.setTimeout(() => {
    emit({
      ...clone(mockSnapshot),
      requestId,
      phase: "done",
      progress: null,
      sources: only === undefined ? mockSources : mockSources.filter((item) => item.id === only),
      newCount: only === undefined ? 1 : 0,
      upToDate: 18,
      requests: only === undefined ? 31 : 4,
      cancelled: false,
      stoppedByTime: false,
      followed: 0,
      error: null,
    });
  }, 400 + steps.length * 180);
}

function clone(snapshot: UpdatesSnapshot): UpdatesSnapshot {
  return {
    findings: snapshot.findings.map((item) => ({ ...item })),
    hidden: snapshot.hidden.map((item) => ({ ...item })),
    suggestions: snapshot.suggestions.map((item) => ({ ...item })),
    sites: snapshot.sites?.map((item) => ({ ...item })),
    lastChecked: snapshot.lastChecked ?? null,
    lost: snapshot.lost?.map((item) => ({ ...item })),
    coverage: { ...snapshot.coverage },
  };
}
