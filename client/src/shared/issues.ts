export type IssueState = "open" | "closed" | "all";
export type IssueInvolvement = "all" | "author" | "assignee" | "mentions";

export type IssueLabel = {
  name: string;
  color: string;
};

export type IssueSummary = {
  number: number;
  repository: string;
  title: string;
  url: string;
  state: string;
  author: string;
  assignees: string[];
  commentsCount: number;
  updatedAt: string;
  createdAt: string;
  labels: IssueLabel[];
};

export type IssueComment = {
  author: string;
  body: string;
  createdAt: string;
};

export type IssueDetail = IssueSummary & {
  body: string;
  comments: IssueComment[];
};

export type IssueListQuery = {
  projectId: string;
  state: IssueState;
  involvement: IssueInvolvement;
  labels: string[];
  author: string;
  cursor?: string;
  limit: number;
  refresh?: boolean;
};

export type IssueListResponse = {
  items: IssueSummary[];
  nextCursor: string | null;
  partial: boolean;
  error?: string;
  fetchedAt: number;
};

export type IssueDetailResponse = {
  item: IssueDetail | null;
  error?: string;
  fetchedAt: number;
};
