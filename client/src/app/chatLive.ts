import type { ChatItem } from "./controller";

/** Legacy persisted-card identifier retained for read compatibility. */
export const LIVE_STEP_ID = "live-step";
export const LIVE_ACTIVITY_ID = "live-activity";
export const LIVE_MESSAGE_IDS = [LIVE_STEP_ID, LIVE_ACTIVITY_ID] as const;

export function isLiveMessageId(id: string): boolean {
  return (LIVE_MESSAGE_IDS as readonly string[]).includes(id);
}

export function findFirstLiveIndex(items: readonly ChatItem[]): number {
  for (let index = 0; index < items.length; index += 1) {
    if (isLiveMessageId(items[index]!.id)) {
      return index;
    }
  }
  return -1;
}

export function findLastLiveIndex(items: readonly ChatItem[]): number {
  for (let index = items.length - 1; index >= 0; index -= 1) {
    if (isLiveMessageId(items[index]!.id)) {
      return index;
    }
  }
  return -1;
}
