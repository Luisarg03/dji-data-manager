export interface VolumePollDeps<T> {
  fetch: () => Promise<T[]>;
  isPaused: () => boolean;
  current: () => { volumes: T[]; error: string | null } | null;
  onVolumes: (volumes: T[]) => void;
  onError: (message: string) => void;
  formatError: (err: unknown) => string;
}

/**
 * Sondeo de volúmenes sin solaparse. Un error conserva la lista anterior y un
 * resultado igual no reemplaza el snapshot (evita re-renders cada 2 s).
 */
export function createVolumePoller<T>(deps: VolumePollDeps<T>): { poll: () => Promise<void> } {
  let inFlight = false;
  return {
    async poll() {
      if (inFlight || deps.isPaused()) return;
      inFlight = true;
      try {
        const volumes = await deps.fetch();
        if (deps.isPaused()) return;
        const current = deps.current();
        if (!current) return;
        if (JSON.stringify(current.volumes) !== JSON.stringify(volumes) || current.error) {
          deps.onVolumes(volumes);
        }
      } catch (err) {
        if (deps.isPaused()) return;
        const current = deps.current();
        if (!current) return;
        const message = deps.formatError(err);
        if (current.error !== message) deps.onError(message);
      } finally {
        inFlight = false;
      }
    },
  };
}
