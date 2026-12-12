type SpectrumRequest<T> = {
  /** Includes wiring, output rate and traces. */
  context: string;
  tracesKey: string;
  rate: number | null;
  /** Includes the requested tone and level. */
  key: string;
  following: boolean;
  send: (current: () => boolean) => Promise<T>;
};

/** Keep the latest request while an analysis is running. */
export function spectrumRequests<T>(
  onResult: (request: SpectrumRequest<T>, data: T) => void,
  onError: (request: SpectrumRequest<T>, error: unknown) => void,
) {
  let wanted: SpectrumRequest<T> | null = null;
  let inFlight = false;
  let timer: ReturnType<typeof setTimeout> | undefined;

  const run = async (request: SpectrumRequest<T>) => {
    inFlight = true;
    const current = () => wanted?.key === request.key;
    try {
      const data = await request.send(current);
      if (current() || (wanted?.following && wanted.context === request.context)) {
        onResult(request, data);
      }
    } catch (error) {
      if (current()) onError(request, error);
    } finally {
      inFlight = false;
      if (wanted && !current()) void run(wanted);
    }
  };

  return {
    update(request: SpectrumRequest<T> | null) {
      const sameKey = wanted?.key === request?.key;
      wanted = request;
      if (sameKey) return;
      clearTimeout(timer);
      if (request && !inFlight) timer = setTimeout(() => void run(request), 200);
    },
  };
}
