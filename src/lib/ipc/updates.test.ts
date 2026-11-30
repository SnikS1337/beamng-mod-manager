import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invoke, isTauri } from "@tauri-apps/api/core";
import {
  CHECK_SITES,
  checkSiteOf,
  updatesConfirmCheck,
  updatesDismiss,
  updatesOpenCheck,
  updatesRestore,
  updatesSnapshot,
} from "./updates";

vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  isTauri: vi.fn(() => false),
  invoke: vi.fn(),
}));

beforeEach(() => {
  vi.mocked(isTauri).mockReturnValue(false);
  vi.mocked(invoke).mockReset();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("заглушка обновлений без Tauri", () => {
  it("скрыть и вернуть обновление, не теряя сайты и время проверки", async () => {
    const before = await updatesSnapshot();
    const first = before.findings[0];
    const hidden = await updatesDismiss(first.modId);
    expect(hidden.findings.some((item) => item.modId === first.modId)).toBe(false);
    expect(hidden.hidden.some((item) => item.modId === first.modId && item.dismissed)).toBe(true);
    expect(hidden.sites?.length).toBe(before.sites?.length);
    expect(hidden.lastChecked).toBe(before.lastChecked);

    const back = await updatesRestore(first.modId);
    expect(back.findings.some((item) => item.modId === first.modId && !item.dismissed)).toBe(true);
    expect(back.sites).toEqual(before.sites);
  });

  it("снимок — копия: правка снаружи не меняет данные", async () => {
    const one = await updatesSnapshot();
    one.findings[0].modName = "испорчено";
    one.sites?.splice(0);
    const two = await updatesSnapshot();
    expect(two.findings[0].modName).not.toBe("испорчено");
    expect(two.sites?.length).toBeGreaterThan(0);
  });
});

describe("ручная проверка ModsFire", () => {
  it("знает ModsFire и определяет его по адресу файлообменника", () => {
    expect(CHECK_SITES.modsfire).toBe("ModsFire");
    expect(checkSiteOf("https://modsfire.com/file/abc")).toBe("modsfire");
    expect(checkSiteOf("https://download.modsfire.com/file/abc")).toBe("modsfire");
  });

  it("в браузере open и confirm возвращают результат без Tauri", async () => {
    vi.useFakeTimers();
    const opening = updatesOpenCheck("modsfire");
    await vi.advanceTimersByTimeAsync(900);
    await expect(opening).resolves.toBe(true);
    await expect(updatesConfirmCheck("modsfire")).resolves.toBe(true);
    await expect(updatesConfirmCheck("unknown")).rejects.toThrow(
      "Этот сайт не просит проверку.",
    );
  });

  it.each(["toString", "__proto__"])(
    "browser mock не принимает inherited key %s за сайт",
    async (source) => {
      await expect(updatesConfirmCheck(source)).rejects.toThrow(
        "Этот сайт не просит проверку.",
      );
      vi.useFakeTimers();
      const opening = updatesOpenCheck(source);
      const rejected = expect(opening).rejects.toThrow("Этот сайт не просит проверку.");
      await vi.advanceTimersByTimeAsync(900);
      await rejected;
    },
  );

  it("browser mock приводит source к lower-case, как Rust check_site", async () => {
    await expect(updatesConfirmCheck("MoDsFiRe")).resolves.toBe(true);
    vi.useFakeTimers();
    const opening = updatesOpenCheck("MODSFIRE");
    await vi.advanceTimersByTimeAsync(900);
    await expect(opening).resolves.toBe(true);
  });

  it("в приложении open и confirm вызывают отдельные Tauri-команды", async () => {
    vi.mocked(isTauri).mockReturnValue(true);
    vi.mocked(invoke).mockResolvedValueOnce(false).mockResolvedValueOnce(true);

    await expect(updatesOpenCheck("modsfire")).resolves.toBe(false);
    await expect(updatesConfirmCheck("modsfire")).resolves.toBe(true);
    expect(invoke).toHaveBeenNthCalledWith(1, "updates_open_check", { source: "modsfire" });
    expect(invoke).toHaveBeenNthCalledWith(2, "updates_confirm_check", { source: "modsfire" });
  });
});

describe("«Это другой мод» для страницы, за которой следим", () => {
  it("убирает обновление и возвращает его по «Отменить»", async () => {
    const { updatesRefollow, updatesUnfollow } = await import("./updates");
    const before = await updatesSnapshot();
    const finding = before.findings[0];
    const after = await updatesUnfollow(finding.modId, finding.source);
    expect(after.findings.some((item) => item.modId === finding.modId)).toBe(false);
    await expect(updatesUnfollow(finding.modId, finding.source)).rejects.toThrow();
    const back = await updatesRefollow(finding.modId, finding.source);
    expect(back.findings.some((item) => item.modId === finding.modId)).toBe(true);
    await expect(updatesRefollow(finding.modId, finding.source)).rejects.toThrow();
  });
});
