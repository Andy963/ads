let passiveModelSyncDepth = 0;

/**
 * Marks synchronous model/effort watcher normalization emissions so downstream
 * WebSocket `model_override` requests are tagged as passive syncs rather than
 * explicit user interventions.
 */
export function runPassiveModelSync<T>(fn: () => T): T {
  passiveModelSyncDepth += 1;
  try {
    return fn();
  } finally {
    passiveModelSyncDepth -= 1;
  }
}

export function isPassiveModelSync(): boolean {
  return passiveModelSyncDepth > 0;
}
