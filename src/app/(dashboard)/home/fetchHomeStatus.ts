type HomeStatus = { bootstrapped: boolean; setupComplete: boolean };

/** Null means unknown, not "first run". Never prompt setup based on a failed read. */
export async function fetchHomeStatus(
  signal: AbortSignal,
  fetcher: typeof fetch = fetch
): Promise<HomeStatus | null> {
  try {
    const res = await fetcher("/api/settings/home", {
      cache: "no-store",
      credentials: "same-origin",
      signal,
    });
    if (!res.ok || signal.aborted) return null;
    const data: unknown = await res.json();
    if (
      signal.aborted ||
      !data ||
      typeof data !== "object" ||
      !("setupComplete" in data) ||
      !("bootstrapped" in data)
    ) {
      return null;
    }
    if (typeof data.setupComplete !== "boolean" || typeof data.bootstrapped !== "boolean") {
      return null;
    }
    return { bootstrapped: data.bootstrapped, setupComplete: data.setupComplete };
  } catch {
    return null;
  }
}
