// @vitest-environment jsdom
import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { IncomingArchiveDto } from "#lib/ipc/incoming.js";
import { StaleGuard } from "#lib/features/download/staleGuard.js";
import DownloadPage from "./+page.svelte";

const ipc = vi.hoisted(() => ({
  downloadAck: vi.fn(),
  downloadBatch: vi.fn(),
  downloadBatchGoto: vi.fn(),
  downloadClose: vi.fn(),
  downloadJobs: vi.fn(),
  downloadPanelState: vi.fn(),
  downloadReady: vi.fn(),
  incomingInspect: vi.fn(),
  incomingInstall: vi.fn(),
  listenDownloadBatch: vi.fn(),
  listenDownloadBatchAdded: vi.fn(),
  listenDownloadCloseAsked: vi.fn(),
  listenDownloadContext: vi.fn(),
  listenDownloadJobs: vi.fn(),
  listenDownloadProgress: vi.fn(),
  listenDownloadReady: vi.fn(),
  listenDownloadState: vi.fn(),
  updatesConfirmCheck: vi.fn(),
  updatesOpenCheck: vi.fn(),
  focusSiteCheck: vi.fn(),
}));

vi.mock("#lib/ipc/download.js", async (importOriginal) => ({
  ...(await importOriginal<typeof import("#lib/ipc/download.js")>()),
  ...ipc,
}));
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  isTauri: () => true,
}));
vi.mock("@tauri-apps/api/event", () => ({ emit: vi.fn(async () => {}) }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn(async () => {}) }));
vi.mock("#lib/ipc/incoming.js", async (importOriginal) => ({
  ...(await importOriginal<typeof import("#lib/ipc/incoming.js")>()),
  incomingInspect: ipc.incomingInspect,
  incomingInstall: ipc.incomingInstall,
}));
vi.mock("#lib/ipc/updates.js", async (importOriginal) => ({
  ...(await importOriginal<typeof import("#lib/ipc/updates.js")>()),
  updatesConfirmCheck: ipc.updatesConfirmCheck,
  updatesOpenCheck: ipc.updatesOpenCheck,
}));
vi.mock("#lib/shell/siteCheck.js", async (importOriginal) => ({
  ...(await importOriginal<typeof import("#lib/shell/siteCheck.js")>()),
  focusSiteCheck: ipc.focusSiteCheck,
}));

const context = {
  modName: "Текущий мод",
  installedVersion: null,
  latestVersion: null,
  pageUrl: "https://www.modhub.us/beamng-drive-mods/bmw-m8-cs-039",
  previewUrl: null,
  role: "vehicle",
};

const modsfireContext = {
  ...context,
  pageUrl: "https://stmods.org/beamng_drive/mods/bmw/",
};

const mismatch = {
  id: 7,
  path: "C:/Downloads/BMW_M8.zip",
  fileName: "BMW_M8.zip",
  state: "downloading",
  error: null,
  actualUrl: "https://evil.example/car.zip",
  identity: "mismatch",
  request: {
    ...context,
    modName: "BMW M8",
    pageUrl: "https://www.modhub.us/beamng-drive-mods/bmw-m8-cs-039",
    origin: {
      source: "modhub",
      sourceId: "bmw-m8-cs",
      cardId: "modhub:bmw-m8-cs",
      pageUrl: "https://www.modhub.us/beamng-drive-mods/bmw-m8-cs-039",
      offerUrl: "https://www.modhub.us/mod/download",
      offerHost: "mods.to",
      fileId: "425874",
      expectedFileName: null,
      expectedSizeBytes: 1234,
    },
  },
};

let target: HTMLDivElement;
let app: ReturnType<typeof mount> | undefined;

function mountPage(): void {
  app = mount(DownloadPage, { target });
}

async function enterModsFireRetry(): Promise<void> {
  ipc.updatesOpenCheck.mockResolvedValue(false);
  await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
  button("Пройти проверку ModsFire").click();
  await vi.waitFor(() => expect(button("Я прошёл — проверить снова")).toBeTruthy());
}

function button(label: string): HTMLButtonElement {
  const found = [...target.querySelectorAll<HTMLButtonElement>("button")].find(
    (item) => item.textContent?.trim() === label,
  );
  if (!found) throw new Error(`Нет кнопки «${label}»`);
  return found;
}

function deferred<T>(): { promise: Promise<T>; resolve: (value: T) => void } {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

beforeEach(() => {
  for (const [name, mock] of Object.entries(ipc)) {
    mock.mockReset();
    if (name.startsWith("listen")) mock.mockResolvedValue(() => {});
  }
  ipc.downloadPanelState.mockResolvedValue(context);
  ipc.downloadJobs.mockResolvedValue([mismatch]);
  ipc.downloadReady.mockResolvedValue([]);
  ipc.downloadBatch.mockResolvedValue([]);
  ipc.downloadAck.mockResolvedValue(undefined);
  ipc.downloadClose.mockResolvedValue(undefined);
  ipc.downloadBatchGoto.mockResolvedValue(undefined);
  ipc.incomingInspect.mockResolvedValue([]);
  ipc.incomingInstall.mockResolvedValue([]);
  ipc.updatesOpenCheck.mockResolvedValue(true);
  ipc.updatesConfirmCheck.mockResolvedValue(true);
  ipc.focusSiteCheck.mockResolvedValue(false);
  target = document.createElement("div");
  document.body.append(target);
});

afterEach(() => {
  if (app) unmount(app);
  app = undefined;
  vi.restoreAllMocks();
  document.body.replaceChildren();
});

describe("проверка ModsFire в шаге Download", () => {
  beforeEach(() => {
    ipc.downloadPanelState.mockResolvedValue(modsfireContext);
  });

  it("показывает компактную помощь и busy во время open-check", async () => {
    const opening = deferred<boolean>();
    ipc.updatesOpenCheck.mockReturnValue(opening.promise);
    mountPage();
    await tick();

    await vi.waitFor(() => {
      expect(target.textContent).toContain("Файлообменник просит “вы человек?”");
    });
    button("Пройти проверку ModsFire").click();
    await tick();

    expect(ipc.updatesOpenCheck).toHaveBeenCalledWith("modsfire");
    expect(button("Открываем проверку…").disabled).toBe(true);
    opening.resolve(false);
    await tick();
    await vi.waitFor(() => expect(button("Я прошёл — проверить снова")).toBeTruthy());
  });

  it("после open false оставляет confirm retry, а успех не нажимает Download", async () => {
    ipc.updatesOpenCheck.mockResolvedValue(false);
    ipc.updatesConfirmCheck.mockResolvedValue(true);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
    button("Пройти проверку ModsFire").click();
    await vi.waitFor(() => expect(button("Я прошёл — проверить снова")).toBeTruthy());
    expect(ipc.updatesConfirmCheck).not.toHaveBeenCalled();

    const clicks = vi.spyOn(HTMLButtonElement.prototype, "click");
    button("Я прошёл — проверить снова").click();
    clicks.mockClear();

    expect(ipc.updatesConfirmCheck).toHaveBeenCalledWith("modsfire");
    await vi.waitFor(() => {
      expect(target.textContent).toContain("ModsFire пускает — нажмите Download на странице ещё раз");
    });
    expect(clicks).not.toHaveBeenCalled();
    expect(target.querySelector(".step.active")?.textContent).toContain("Нажмите Download");
    expect(ipc.downloadBatchGoto).not.toHaveBeenCalled();
    expect(ipc.downloadClose).not.toHaveBeenCalled();
  });

  it("retry открывает закрытое окно через focus с fallback на open", async () => {
    ipc.updatesOpenCheck.mockResolvedValue(false);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
    button("Пройти проверку ModsFire").click();
    await vi.waitFor(() => expect(button("Я прошёл — проверить снова")).toBeTruthy());
    ipc.focusSiteCheck.mockClear();
    ipc.updatesOpenCheck.mockClear();

    button("Открыть/показать окно проверки").click();

    await vi.waitFor(() => {
      expect(ipc.focusSiteCheck).toHaveBeenCalledWith("modsfire");
      expect(ipc.updatesOpenCheck).toHaveBeenCalledTimes(1);
      expect(button("Открыть/показать окно проверки").disabled).toBe(false);
    });
    expect(ipc.updatesConfirmCheck).not.toHaveBeenCalled();
  });

  it("retry показывает уже открытое окно и не открывает второе", async () => {
    ipc.updatesOpenCheck.mockResolvedValue(false);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
    button("Пройти проверку ModsFire").click();
    await vi.waitFor(() => expect(button("Я прошёл — проверить снова")).toBeTruthy());
    ipc.focusSiteCheck.mockClear();
    ipc.updatesOpenCheck.mockClear();
    ipc.focusSiteCheck.mockResolvedValue(true);

    button("Открыть/показать окно проверки").click();

    await vi.waitFor(() => {
      expect(ipc.focusSiteCheck).toHaveBeenCalledWith("modsfire");
      expect(button("Открыть/показать окно проверки").disabled).toBe(false);
    });
    expect(ipc.updatesOpenCheck).not.toHaveBeenCalled();
    expect(ipc.updatesConfirmCheck).not.toHaveBeenCalled();
  });

  it("ошибка повторного открытия оставляет и open, и confirm retry", async () => {
    ipc.updatesOpenCheck.mockRejectedValue(new Error("Таймаут ожидания проверки"));
    mountPage();
    await tick();
    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
    button("Пройти проверку ModsFire").click();
    await vi.waitFor(() => expect(button("Я прошёл — проверить снова")).toBeTruthy());
    ipc.focusSiteCheck.mockClear();
    ipc.updatesOpenCheck.mockClear();
    ipc.updatesOpenCheck.mockRejectedValue(new Error("Окно не открылось"));

    button("Открыть/показать окно проверки").click();

    await vi.waitFor(() => {
      expect(target.textContent).toContain("Окно не открылось");
      expect(button("Открыть/показать окно проверки").disabled).toBe(false);
      expect(button("Я прошёл — проверить снова").disabled).toBe(false);
    });
    expect(ipc.focusSiteCheck).toHaveBeenCalledWith("modsfire");
    expect(ipc.updatesOpenCheck).toHaveBeenCalledTimes(1);
  });

  it("confirm false оставляет возможность повторить проверку", async () => {
    ipc.updatesOpenCheck.mockResolvedValue(false);
    ipc.updatesConfirmCheck.mockResolvedValue(false);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
    button("Пройти проверку ModsFire").click();
    await vi.waitFor(() => expect(button("Я прошёл — проверить снова")).toBeTruthy());
    button("Я прошёл — проверить снова").click();

    await vi.waitFor(() => {
      expect(target.textContent).toContain("ModsFire всё ещё просит проверку");
      expect(button("Я прошёл — проверить снова").disabled).toBe(false);
    });
  });

  it("confirm false позволяет открыть закрытое окно проверки", async () => {
    ipc.updatesOpenCheck.mockResolvedValue(false);
    ipc.updatesConfirmCheck.mockResolvedValue(false);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
    button("Пройти проверку ModsFire").click();
    await vi.waitFor(() => expect(button("Я прошёл — проверить снова")).toBeTruthy());
    button("Я прошёл — проверить снова").click();

    await vi.waitFor(() => {
      expect(target.textContent).toContain("ModsFire всё ещё просит проверку");
      expect(button("Я прошёл — проверить снова").disabled).toBe(false);
    });
    expect(button("Открыть/показать окно проверки")).toBeTruthy();
    ipc.focusSiteCheck.mockClear();
    ipc.updatesOpenCheck.mockClear();

    button("Открыть/показать окно проверки").click();

    await vi.waitFor(() => {
      expect(ipc.focusSiteCheck).toHaveBeenCalledWith("modsfire");
      expect(ipc.updatesOpenCheck).toHaveBeenCalledTimes(1);
      expect(button("Открыть/показать окно проверки").disabled).toBe(false);
    });
    expect(ipc.updatesConfirmCheck).toHaveBeenCalledTimes(1);
  });

  it("timeout/ошибка open-check показывают причину и оставляют confirm retry", async () => {
    ipc.updatesOpenCheck.mockRejectedValue(new Error("Таймаут ожидания проверки"));
    mountPage();
    await tick();
    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
    button("Пройти проверку ModsFire").click();

    await vi.waitFor(() => {
      expect(target.textContent).toContain("Не удалось открыть проверку ModsFire");
      expect(target.textContent).toContain("Таймаут ожидания проверки");
      expect(button("Я прошёл — проверить снова")).toBeTruthy();
    });
  });

  it("открытая проверка не блокирует обычные события загрузки", async () => {
    const opening = deferred<boolean>();
    ipc.updatesOpenCheck.mockReturnValue(opening.promise);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(ipc.listenDownloadState).toHaveBeenCalled());
    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
    button("Пройти проверку ModsFire").click();
    const onState = ipc.listenDownloadState.mock.calls[0][0] as (event: {
      step: number;
      title: string;
      detail: string;
      error: string | null;
    }) => void;

    onState({ step: 2, title: "Файл скачивается", detail: "Менеджер заберёт файл.", error: null });
    await tick();

    expect(target.textContent).toContain("Файл скачивается");
    expect(target.textContent).not.toContain("Файлообменник просит “вы человек?”");
    opening.resolve(false);
    await tick();
  });
  it("отложенный initial snapshot не перезаписывает новый context и активную проверку", async () => {
    const snapshot = deferred<typeof context | null>();
    ipc.downloadPanelState.mockReturnValue(snapshot.promise);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(ipc.listenDownloadContext).toHaveBeenCalled());
    const onContext = ipc.listenDownloadContext.mock.calls[0][0] as (
      value: typeof context,
    ) => void;
    onContext(modsfireContext);
    await tick();
    await enterModsFireRetry();
    const confirmation = deferred<boolean>();
    ipc.updatesConfirmCheck.mockReturnValue(confirmation.promise);
    button("Я прошёл — проверить снова").click();
    await tick();
    expect(button("Проверяем…").disabled).toBe(true);

    snapshot.resolve({
      ...context,
      modName: "Старый снимок",
      pageUrl: "https://www.beamng.games/",
    });
    await snapshot.promise;
    await tick();

    expect(target.textContent).toContain("stmods.org");
    expect(target.textContent).not.toContain("Старый снимок");
    expect(button("Проверяем…").disabled).toBe(true);
    confirmation.resolve(true);
    await confirmation.promise;
    await tick();
    expect(target.textContent).toContain("ModsFire пускает");
  });

  it("closeNow инвалидирует незавершённую проверку и снимает busy", async () => {
    ipc.downloadJobs.mockResolvedValue([]);
    mountPage();
    await tick();
    await enterModsFireRetry();
    const confirmation = deferred<boolean>();
    ipc.updatesConfirmCheck.mockReturnValue(confirmation.promise);
    button("Я прошёл — проверить снова").click();
    await tick();
    expect(button("Проверяем…").disabled).toBe(true);

    button("Закрыть").click();
    await vi.waitFor(() => expect(ipc.downloadClose).toHaveBeenCalled());

    expect(button("Пройти проверку ModsFire").disabled).toBe(false);
    confirmation.resolve(true);
    await confirmation.promise;
    await tick();
    expect(target.textContent).not.toContain("ModsFire пускает");
    expect(button("Пройти проверку ModsFire").disabled).toBe(false);
  });

  it("cleanup делает token отложенной проверки stale", async () => {
    mountPage();
    await tick();
    await enterModsFireRetry();
    const current = vi.spyOn(StaleGuard.prototype, "isCurrent");
    const confirmation = deferred<boolean>();
    ipc.updatesConfirmCheck.mockReturnValue(confirmation.promise);
    button("Я прошёл — проверить снова").click();
    await tick();

    if (!app) throw new Error("Страница не смонтирована");
    unmount(app);
    app = undefined;
    confirmation.resolve(true);
    await confirmation.promise;
    await tick();

    expect(current.mock.results.at(-1)?.value).toBe(false);
  });

  it.each([
    ["BeamNG", "https://www.beamng.games/"],
    ["ModHub", "https://www.modhub.us/beamng-drive-mods/bmw"],
    ["direct foreign", "https://example.org/mod.zip"],
    ["lookalike", "https://modsfire.com.evil.example/file"],
  ])("не показывает панель ModsFire для %s", async (_name, pageUrl) => {
    ipc.downloadPanelState.mockResolvedValue({ ...context, pageUrl });
    mountPage();
    await tick();

    await vi.waitFor(() => expect(ipc.listenDownloadState).toHaveBeenCalled());
    expect(target.textContent).not.toContain("Файлообменник просит “вы человек?”");
    expect(target.textContent).not.toContain("Пройти проверку ModsFire");
  });

  it.each([
    "https://stmods.org/beamng_drive/mods/bmw/",
    "https://modsgaming.ru/mod/",
    "https://www.modsgaming.us/mod/",
    "https://download.modsfire.com/file/abc",
  ])("показывает панель для разрешённого page host %s", async (pageUrl) => {
    ipc.downloadPanelState.mockResolvedValue({ ...context, pageUrl });
    mountPage();
    await tick();

    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
  });

  it("показывает панель для поискового потока с offerHost=modsfire", async () => {
    const pageUrl = "https://example.org/search";
    ipc.downloadPanelState.mockResolvedValue({
      ...context,
      pageUrl,
      origin: {
        source: "stmods",
        sourceId: "bmw",
        cardId: "stmods:bmw",
        pageUrl,
        offerUrl: null,
        offerHost: "modsfire",
        fileId: null,
        expectedFileName: null,
        expectedSizeBytes: null,
      },
    });
    mountPage();
    await tick();

    await vi.waitFor(() => expect(button("Пройти проверку ModsFire")).toBeTruthy());
  });
});

describe("панель происхождения загрузки", () => {
  it("показывает card → source → offer host → адрес запроса и mismatch без блокировки", async () => {
    mountPage();
    await tick();
    await vi.waitFor(() => {
      expect(target.textContent).toContain("BMW M8 → modhub → mods.to → адрес запроса: evil.example");
    });
    expect(target.textContent).toContain("Проверка: Не совпадает");
    expect(target.textContent).toContain(
      "Запрос пошёл на другой хост, чем ожидался. Проверьте архив перед установкой.",
    );
    expect(target.textContent).toContain("Качается");
  });

  it("предупреждение mismatch не исчезает в состоянии done + reviewing", async () => {
    const done = { ...mismatch, state: "done" as const };
    ipc.downloadJobs.mockResolvedValue([done]);
    let finishInspect!: (value: IncomingArchiveDto[]) => void;
    ipc.incomingInspect.mockReturnValue(new Promise((resolve) => { finishInspect = resolve; }));
    mountPage();
    await tick();
    await vi.waitFor(() => expect(ipc.listenDownloadReady).toHaveBeenCalled());
    const ready = ipc.listenDownloadReady.mock.calls[0][0] as (job: typeof done) => void;

    ready(done);
    await tick();

    expect(target.textContent).toContain("Проверяем архив…");
    await vi.waitFor(() => {
      expect(target.textContent).toContain("Проверка: Не совпадает");
      expect(target.textContent).toContain("Запрос пошёл на другой хост");
    });
    finishInspect([
      { source: done.path, workDir: "C:/work", problem: null, items: [], validation: null },
    ]);
    await tick();
  });

  it("показывает advisory card validation и не блокирует установку", async () => {
    const done = { ...mismatch, state: "done" as const };
    ipc.downloadJobs.mockResolvedValue([done]);
    ipc.incomingInspect.mockResolvedValue([
      {
        source: done.path,
        workDir: "C:/work",
        problem: null,
        validation: {
          status: "mismatch",
          reasons: ["Название и содержимое не совпадают с выбранной карточкой."],
          observedTitles: ["Toyota Sienna"],
        },
        items: [
          {
            zipPath: "C:/work/sienna.zip",
            fileName: "sienna.zip",
            size: 100,
            title: "Toyota Sienna",
            kind: "new",
            replaces: null,
            replacesEnabled: true,
            replacesSubFolder: null,
            locked: false,
            repacked: false,
            blocked: false,
            warnings: false,
            findings: [],
            similarTo: null,
          },
        ],
      },
    ]);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(ipc.listenDownloadReady).toHaveBeenCalled());
    const ready = ipc.listenDownloadReady.mock.calls[0][0] as (job: typeof done) => void;

    ready(done);
    await tick();

    await vi.waitFor(() => {
      expect(target.textContent).toContain("Возможно, это не тот мод");
      expect(target.textContent).toContain("Toyota Sienna");
    });
    expect(ipc.incomingInspect).toHaveBeenCalledWith([done.path], {
      title: "BMW M8",
      fileName: null,
      sizeBytes: 1234,
    });
    expect(button("Установить").disabled).toBe(false);
  });

  const installableArchive = (path: string) => ({
    source: path,
    workDir: "C:/work",
    problem: null,
    validation: null,
    items: [
      {
        zipPath: "C:/work/sienna.zip",
        fileName: "sienna.zip",
        size: 100,
        title: "Toyota Sienna",
        kind: "new" as const,
        replaces: null,
        replacesEnabled: true,
        replacesSubFolder: null,
        locked: false,
        repacked: false,
        blocked: false,
        warnings: false,
        findings: [],
        similarTo: null,
      },
    ],
  });

  it("после установки убирает архив из очереди", async () => {
    const done = { ...mismatch, state: "done" as const };
    ipc.downloadJobs.mockResolvedValue([done]);
    ipc.incomingInspect.mockResolvedValue([installableArchive(done.path)]);
    ipc.incomingInstall.mockResolvedValue([
      {
        success: true,
        message: null,
        warning: null,
        fileName: "sienna.zip",
        replaces: null,
        backupId: null,
        wasDisabled: false,
        sameName: false,
        installedToken: "token",
      },
    ]);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(ipc.listenDownloadReady).toHaveBeenCalled());
    const ready = ipc.listenDownloadReady.mock.calls[0][0] as (job: typeof done) => void;

    ready(done);
    await vi.waitFor(() => expect(button("Установить")).toBeTruthy());
    button("Установить").click();

    await vi.waitFor(() => expect(ipc.downloadAck).toHaveBeenCalledWith(done.path));
  });

  it("после явной отмены убирает архив из очереди", async () => {
    const done = { ...mismatch, state: "done" as const };
    ipc.downloadJobs.mockResolvedValue([done]);
    ipc.incomingInspect.mockResolvedValue([installableArchive(done.path)]);
    mountPage();
    await tick();
    await vi.waitFor(() => expect(ipc.listenDownloadReady).toHaveBeenCalled());
    const ready = ipc.listenDownloadReady.mock.calls[0][0] as (job: typeof done) => void;

    ready(done);
    await vi.waitFor(() => expect(button("Отмена")).toBeTruthy());
    button("Отмена").click();

    await vi.waitFor(() => expect(ipc.downloadAck).toHaveBeenCalledWith(done.path));
  });

  it("update без origin не показывает route и identity", async () => {
    const update = {
      ...mismatch,
      state: "failed" as const,
      error: "Сайт оборвал загрузку.",
      identity: "unverified" as const,
      request: { ...context, modName: "Car", pageUrl: "https://modland.test/car" },
    };
    ipc.downloadJobs.mockResolvedValue([update]);
    mountPage();
    await tick();

    await vi.waitFor(() => expect(target.textContent).toContain("Не скачался: Сайт оборвал загрузку."));
    expect(target.textContent).not.toContain("Проверка:");
    expect(target.textContent).not.toContain("→");
  });
});
