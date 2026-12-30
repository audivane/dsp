// The engine's one shared WebAssembly.Memory, sized as large as the host grants.
//
// Shared memory needs an explicit maximum. Try 4 GiB down to 512 MiB; phones
// often refuse the larger reservations. The engine reads the granted maximum
// through the `audivane.memory_max_bytes` import.

export const ENGINE_MEMORY_INITIAL_PAGES = 1024; // 64 MiB
export const ENGINE_MEMORY_TRIAL_PAGES = [65536, 32768, 16384, 8192] as const; // 4 GiB .. 512 MiB

export interface EngineMemory {
  memory: WebAssembly.Memory;
  initialPages: number;
  maximumPages: number;
  maximumBytes: number;
}

export type MemoryFactory = (descriptor: WebAssembly.MemoryDescriptor) => WebAssembly.Memory;

function defaultFactory(descriptor: WebAssembly.MemoryDescriptor): WebAssembly.Memory {
  return new WebAssembly.Memory(descriptor);
}

export function createEngineMemory(factory: MemoryFactory = defaultFactory): EngineMemory {
  const errors: string[] = [];
  for (const maximumPages of ENGINE_MEMORY_TRIAL_PAGES) {
    try {
      const memory = factory({
        initial: ENGINE_MEMORY_INITIAL_PAGES,
        maximum: maximumPages,
        shared: true,
      });
      return {
        memory,
        initialPages: ENGINE_MEMORY_INITIAL_PAGES,
        maximumPages,
        maximumBytes: maximumPages * 65536,
      };
    } catch (e) {
      errors.push(`${maximumPages * 65536} bytes: ${e instanceof Error ? e.message : String(e)}`);
    }
  }
  throw new Error(`Could not create a shared WebAssembly.Memory with at least a 512 MiB maximum (${errors.join("; ")})`);
}
