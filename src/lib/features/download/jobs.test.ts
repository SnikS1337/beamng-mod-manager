import { describe, expect, it } from "vitest";
import type { DownloadJob, DownloadRequest } from "#lib/ipc/download.js";
import {
  chipText,
  closeQuestion,
  jobForPage,
  jobRows,
  modProgress,
  overallProgress,
  pruneProgress,
  restarted,
  track,
  viewOf,
} from "./jobs";
import { STALL_AFTER_MS } from "./progress";

function request(name: string): DownloadRequest {
  return {
    modName: name,
    installedVersion: null,
    latestVersion: null,
    pageUrl: `https://stmods.org/mods/${name}/`,
    previewUrl: null,
    role: null,
    origin: null,
  };
}

let nextJobId = 1;

function job(name: string, state: DownloadJob["state"] = "downloading", error: string | null = null): DownloadJob {
  return {
    id: nextJobId++,
    path: `C:/Downloads/${name}.zip`,
    fileName: `${name}.zip`,
    request: request(name),
    actualUrl: null,
    identity: "unverified",
    state,
    error,
  };
}

const progress = (path: string, received: number, total: number | null = 1000, jobId: number | null = null) => ({
  path,
  jobId,
  received,
  total,
  speed: null,
});

describe("несколько загрузок сразу", () => {
  it("ход каждой — в свою строку, полоска не прыгает", () => {
    let known = track({}, progress("a.zip", 100), 1000);
    known = track(known, progress("b.zip", 900), 1100);
    known = track(known, progress("a.zip", 200), 1200);
    expect(known["a.zip"].progress.received).toBe(200);
    expect(known["b.zip"].progress.received).toBe(900);
    expect(known["a.zip"].changedAt).toBe(1200);
    // Те же байты — время движения не сдвигается: стоящая загрузка видна.
    known = track(known, progress("b.zip", 900), 5000);
    expect(known["b.zip"].changedAt).toBe(1100);
  });

  it("поздний прогресс старой загрузки не перезаписывает новую с тем же путём", () => {
    const first = job("same");
    const second = { ...job("same"), id: first.id + 1 };
    let known = track({}, { ...progress(first.path, 900), jobId: first.id }, 0);
    known = track(known, { ...progress(second.path, 100), jobId: second.id }, 1);
    known = track(known, { ...progress(first.path, 800), jobId: first.id }, 2);

    expect(viewOf(second, known, 2)?.percent).toBe(10);
  });

  it("убирает прогресс старых поколений после повторной загрузки", () => {
    const old = job("same");
    const current = { ...job("same"), id: old.id + 1 };
    let known = track({}, { ...progress(old.path, 900), jobId: old.id }, 0);
    known = track(known, { ...progress(current.path, 100), jobId: current.id }, 1);

    const pruned = pruneProgress(known, [current]);

    expect(Object.keys(pruned)).toEqual([String(current.id)]);
    expect(viewOf(current, pruned, 1)?.percent).toBe(10);
  });

  it("в главной полоске — загрузка открытой страницы", () => {
    const jobs = [job("first"), job("second")];
    expect(jobForPage(jobs, request("second").pageUrl)?.path).toBe(jobs[1].path);
    expect(jobForPage(jobs, request("third").pageUrl)).toBeNull();
    expect(jobForPage([job("first", "done")], request("first").pageUrl)).toBeNull();
    expect(jobForPage(jobs, null)).toBeNull();
  });

  it("процент считается по своему файлу", () => {
    const first = job("first");
    const known = track({}, progress(first.path, 500, 1000), 0);
    expect(viewOf(first, known, 0)?.percent).toBe(50);
    expect(viewOf(job("second"), known, 0)).toBeNull();
  });
});

describe("список загрузок в окне", () => {
  const options = (over: Partial<Parameters<typeof jobRows>[1]> = {}) => ({
    currentPage: request("second").pageUrl,
    reviewing: null,
    queued: [],
    seen: new Set<string>(),
    ...over,
  });

  it("первый мод качается, пока открыт второй — первый виден в списке", () => {
    const first = job("first");
    const second = job("second");
    const rows = jobRows([first, second], options());
    expect(rows.map((row) => row.job.path)).toEqual([first.path]);
    expect(rows[0].text).toBe("Качается");
  });

  it("пока проверяем архив, загрузка открытой страницы тоже в списке", () => {
    const first = job("first", "done");
    const second = job("second");
    const rows = jobRows([first, second], options({ reviewing: first.path }));
    expect(rows.map((row) => row.job.path)).toEqual([second.path]);
  });

  it("докачанный ждёт своей очереди, оборванный показывает причину", () => {
    const waiting = job("waiting", "done");
    const reviewed = job("reviewed", "done");
    const broken = job("broken", "failed", "Загрузка зависла");
    const shown = { ...job("second", "failed", "Сайт не отдал файл."), path: "C:/Downloads/here.zip" };
    const rows = jobRows(
      [waiting, reviewed, broken, shown],
      options({ queued: [waiting.path], seen: new Set([shown.path]) }),
    );
    expect(rows.map((row) => row.text)).toEqual([
      "Скачан — проверим следом",
      "Не скачался: Загрузка зависла",
    ]);
  });

  it("обрыв открытой страницы во время проверки другого архива не теряется", () => {
    // В шаги он не попал (там архив) — значит, виден в списке.
    const here = job("second", "failed", "Загрузка зависла");
    const rows = jobRows([here], options({ reviewing: "C:/Downloads/other.zip" }));
    expect(rows.map((row) => row.text)).toEqual(["Не скачался: Загрузка зависла"]);
  });

  it("mismatch остаётся видимым, пока его архив проверяется", () => {
    const mismatch = {
      ...job("BMW M8", "done"),
      actualUrl: "https://evil.example/car.zip",
      identity: "mismatch" as const,
      request: {
        ...request("BMW M8"),
        origin: {
          source: "modhub",
          sourceId: "bmw-m8-cs",
          cardId: "modhub:bmw-m8-cs",
          pageUrl: "https://www.modhub.us/beamng-drive-mods/bmw-m8-cs-039",
          offerUrl: "https://mods.to/car.zip",
          offerHost: "mods.to",
          fileId: null,
          expectedFileName: null,
          expectedSizeBytes: null,
        },
      },
    };

    const rows = jobRows([mismatch], options({ reviewing: mismatch.path }));

    expect(rows).toHaveLength(1);
    expect(rows[0].job.id).toBe(mismatch.id);
    expect(rows[0].identityText).toBe("Не совпадает");
    expect(rows[0].warning).toContain("Запрос пошёл на другой хост");
  });

  it("обновление без origin не показывает выдуманный route и identity", () => {
    const update = {
      ...job("Car", "failed", "Сайт оборвал загрузку."),
      actualUrl: "https://modland.test/car.zip",
      request: {
        ...request("Car"),
        installedVersion: "1.0",
        latestVersion: "2.0",
        modId: "car-id",
      },
    };

    const [row] = jobRows([update], options());

    expect(row.text).toBe("Не скачался: Сайт оборвал загрузку.");
    expect(row.route).toBeNull();
    expect(row.identityText).toBeNull();
    expect(row.warning).toBeNull();
  });

  it("показывает происхождение загрузки и предупреждает о другом хосте", () => {
    const mismatch = {
      ...job("BMW M8", "done"),
      actualUrl: "https://evil.example/car.zip",
      identity: "mismatch" as const,
      request: {
        ...request("BMW M8"),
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
    const [row] = jobRows([mismatch], options({ queued: [mismatch.path] }));

    expect(row).toMatchObject({
      route: "BMW M8 → modhub → mods.to → адрес запроса: evil.example",
      identityText: "Не совпадает",
      warning: "Запрос пошёл на другой хост, чем ожидался. Проверьте архив перед установкой.",
    });
    expect(row.job).toMatchObject({
      actualUrl: "https://evil.example/car.zip",
      identity: "mismatch",
    });
  });
});

describe("закрытие при идущей загрузке", () => {
  it("терять нечего — не спрашиваем", () => {
    expect(closeQuestion([job("a", "done")], [])).toBeNull();
    expect(closeQuestion([], [])).toBeNull();
  });

  it("называет, что оборвётся и что останется неустановленным", () => {
    expect(closeQuestion([job("Dummy")], [])).toBe(
      "Ещё качается «Dummy» — загрузка оборвётся, файл удалится.",
    );
    expect(closeQuestion([job("a"), job("b")], [job("c", "done")])).toBe(
      "Ещё качаются 2 мода — загрузки оборвутся, файлы удалятся. «c» скачан, но не установлен — архив останется в папке загрузок.",
    );
  });
});

describe("плашка главного окна", () => {
  it("в главном окне видно, что и сколько качается", () => {
    const one = job("Dummy");
    expect(chipText([], {}, 0)).toBeNull();
    expect(chipText([job("a", "done")], {}, 0)).toBeNull();
    expect(chipText([one], {}, 0)).toBe("Скачивается «Dummy»");
    expect(chipText([one], track({}, progress(one.path, 420, 1000), 0), 0)).toBe(
      "Скачивается «Dummy» · 42 %",
    );
    expect(chipText([one, job("b"), job("c")], {}, 0)).toBe("Скачиваются 3 мода");
  });
});

describe("тот же файл скачали снова", () => {
  it("новая загрузка под прежним именем — снова новая", () => {
    const old = job("Dummy", "done");
    const again = job("Dummy");
    expect(restarted([old], [again])).toEqual([again.path]);
    expect(restarted([again], [again]), "та же загрузка идёт дальше").toEqual([]);
    expect(restarted([], [again])).toEqual([again.path]);
    expect(restarted([again], [{ ...again, state: "done" }])).toEqual([]);
  });
});

describe("ход обновления на карточке мода", () => {
  const forMod = (name: string, modId: string): DownloadJob => ({
    ...job(name),
    request: { ...request(name), modId },
  });

  it("загрузка этого мода — проценты; чужая — ничего", () => {
    const car = forMod("car", "car-id");
    const known = track({}, progress(car.path, 250, 1000), 0);
    expect(modProgress([car], known, "car-id")).toEqual({ percent: 25 });
    expect(modProgress([car], known, "other")).toBeNull();
  });

  it("размер неизвестен или хода ещё нет — полоска «бежит»", () => {
    const car = forMod("car", "car-id");
    expect(modProgress([car], {}, "car-id")).toEqual({ percent: null });
    const known = track({}, progress(car.path, 250, null), 0);
    expect(modProgress([car], known, "car-id")).toEqual({ percent: null });
  });

  it("скачанная или упавшая загрузка полоску не держит", () => {
    const done = { ...forMod("car", "car-id"), state: "done" as const };
    const failed = { ...forMod("car", "car-id"), state: "failed" as const };
    expect(modProgress([done, failed], {}, "car-id")).toBeNull();
  });

  it("больше размера файла полоска не растёт", () => {
    const car = forMod("car", "car-id");
    const known = track({}, progress(car.path, 1500, 1000), 0);
    expect(modProgress([car], known, "car-id")).toEqual({ percent: 100 });
  });
});

describe("общий ход загрузок для панели задач", () => {
  it("складывает байты всех загрузок", () => {
    const a = job("a");
    const b = job("b");
    let known = track({}, progress(a.path, 100, 1000), 0);
    known = track(known, progress(b.path, 900, 1000), 0);
    expect(overallProgress([a, b], known, 0)).toEqual({ percent: 50, stalled: false });
  });

  it("у одной размер неизвестен — без процента", () => {
    const a = job("a");
    const b = job("b");
    let known = track({}, progress(a.path, 100, 1000), 0);
    known = track(known, progress(b.path, 100, null), 0);
    expect(overallProgress([a, b], known, 0)).toEqual({ percent: null, stalled: false });
  });

  it("стоят все — пауза; движется хоть одна — не пауза", () => {
    const a = job("a");
    const b = job("b");
    let known = track({}, progress(a.path, 100, 1000), 0);
    known = track(known, progress(b.path, 100, 1000), 0);
    expect(overallProgress([a, b], known, STALL_AFTER_MS)?.stalled).toBe(true);
    known = track(known, progress(b.path, 200, 1000), STALL_AFTER_MS - 1);
    expect(overallProgress([a, b], known, STALL_AFTER_MS)?.stalled).toBe(false);
  });

  it("ничего не качается — ничего", () => {
    expect(overallProgress([job("a", "done")], {}, 0)).toBeNull();
  });
});
