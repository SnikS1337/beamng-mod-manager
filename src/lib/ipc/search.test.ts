import { beforeEach, describe, expect, it, vi } from "vitest";
import { isTauri } from "@tauri-apps/api/core";
import {
  searchLearning,
  searchLearningReset,
  searchLearningSet,
  searchPrefer,
} from "./search.js";

vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  isTauri: vi.fn(() => false),
  invoke: vi.fn(),
}));

beforeEach(async () => {
  vi.mocked(isTauri).mockReturnValue(false);
  await searchLearningReset();
  await searchLearningSet(true);
});

describe("локальное обучение ранжированию без Tauri", () => {
  it("запоминает запрос и выбор сайта, схлопывая регистр и пробелы", async () => {
    await searchPrefer("  BMW   M5 ", "modland");
    await searchPrefer("bmw m5", "modland");

    expect(await searchLearning()).toEqual({ enabled: true, queries: 1, choices: 2 });
  });

  it("выключенное обучение не запоминает новые выборы", async () => {
    await searchLearningSet(false);
    await searchPrefer("bmw m5", "modland");

    expect(await searchLearning()).toEqual({ enabled: false, queries: 0, choices: 0 });
  });

  it("сброс забывает выборы, но не переключатель", async () => {
    await searchPrefer("bmw m5", "modland");
    await searchLearningSet(false);

    expect(await searchLearningReset()).toEqual({ enabled: false, queries: 0, choices: 0 });
  });
});
