import test from "node:test";
import assert from "node:assert/strict";
import { createVolumePoller } from "../src/lib/volumePoll.ts";

test("un volumen que aparece después se entrega a la UI y no se solapan polls", async () => {
  let state: { volumes: string[]; error: string | null } = { volumes: [], error: null };
  let calls = 0;
  let release!: (value: string[]) => void;
  const gate = new Promise<string[]>((resolve) => {
    release = resolve;
  });
  const poller = createVolumePoller<string>({
    fetch: () => {
      calls += 1;
      return gate;
    },
    isPaused: () => false,
    current: () => state,
    onVolumes: (volumes) => {
      state = { volumes, error: null };
    },
    onError: (message) => {
      state = { ...state, error: message };
    },
    formatError: String,
  });
  const first = poller.poll();
  const second = poller.poll(); // debe ignorarse mientras el primero está en vuelo
  assert.equal(calls, 1);
  release(["POCKET-LATE"]);
  await Promise.all([first, second]);
  assert.deepEqual(state, { volumes: ["POCKET-LATE"], error: null });
  // Un resultado idéntico no reemplaza el estado.
  let applied = 0;
  const pollerSame = createVolumePoller<string>({
    fetch: async () => ["POCKET-LATE"],
    isPaused: () => false,
    current: () => state,
    onVolumes: () => {
      applied += 1;
    },
    onError: () => {},
    formatError: String,
  });
  await pollerSame.poll();
  assert.equal(applied, 0);
});

test("un error de sondeo conserva la lista de volúmenes y solo muestra el error", async () => {
  let state: { volumes: string[]; error: string | null } = {
    volumes: ["POCKET4"],
    error: null,
  };
  let errorCalls = 0;
  const poller = createVolumePoller<string>({
    fetch: async () => {
      throw new Error("lsblk ocupado");
    },
    isPaused: () => false,
    current: () => state,
    onVolumes: () => {
      state = { ...state, volumes: [], error: null };
    },
    onError: (message) => {
      errorCalls += 1;
      state = { ...state, error: message };
    },
    formatError: (err) => (err instanceof Error ? err.message : String(err)),
  });
  await poller.poll();
  assert.deepEqual(state, { volumes: ["POCKET4"], error: "lsblk ocupado" });
  await poller.poll(); // mismo error: no repite actualización
  assert.equal(errorCalls, 1);
});

test("no sondea si la app está ocupada u oculta", async () => {
  let calls = 0;
  const poller = createVolumePoller<string>({
    fetch: async () => {
      calls += 1;
      return [];
    },
    isPaused: () => true,
    current: () => ({ volumes: [], error: null }),
    onVolumes: () => {},
    onError: () => {},
    formatError: String,
  });
  await poller.poll();
  assert.equal(calls, 0);
});
