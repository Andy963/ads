import type {
  IssueDetailResponse,
  IssueListQuery,
  IssueListResponse,
} from "../shared/issues.js";

function buildListUrl(query: IssueListQuery): string {
  const params = new URLSearchParams({
    projectId: query.projectId,
    state: query.state,
    involvement: query.involvement,
    limit: String(query.limit),
  });
  for (const label of query.labels) params.append("label", label);
  if (query.author.trim()) params.set("author", query.author.trim());
  if (query.cursor) params.set("cursor", query.cursor);
  if (query.refresh) params.set("refresh", "1");
  return `/api/issues?${params.toString()}`;
}

async function readJson<T>(response: Response): Promise<T> {
  const payload = await response.json().catch(() => ({})) as T & { error?: string };
  if (!response.ok && !payload.error) {
    throw new Error(`Issue request failed (${response.status})`);
  }
  return payload;
}

export async function fetchIssues(query: IssueListQuery, signal?: AbortSignal): Promise<IssueListResponse> {
  const response = await fetch(buildListUrl(query), { credentials: "include", signal });
  const payload = await readJson<Partial<IssueListResponse>>(response);
  return {
    items: Array.isArray(payload.items) ? payload.items : [],
    nextCursor: typeof payload.nextCursor === "string" ? payload.nextCursor : null,
    partial: Boolean(payload.partial),
    ...(payload.error ? { error: payload.error } : {}),
    fetchedAt: Number(payload.fetchedAt) || Date.now(),
  };
}

export async function fetchIssueDetail(
  projectId: string,
  number: number,
  signal?: AbortSignal,
): Promise<IssueDetailResponse> {
  const params = new URLSearchParams({ projectId });
  const response = await fetch(`/api/issues/${encodeURIComponent(String(number))}?${params.toString()}`, {
    credentials: "include",
    signal,
  });
  const payload = await readJson<Partial<IssueDetailResponse>>(response);
  return {
    item: payload.item ?? null,
    ...(payload.error ? { error: payload.error } : {}),
    fetchedAt: Number(payload.fetchedAt) || Date.now(),
  };
}
