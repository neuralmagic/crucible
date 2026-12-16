// The issue-status wire vocabulary — the exact kebab-case spellings `Status::parse` accepts
// (crucible-controller/src/model.rs). `?status=` filter values and status Labels both key off
// these; an underscored spelling 400s the API.
export const ISSUE_STATUSES = [
  'new',
  'running',
  'parked',
  'done',
] as const;

export type IssueStatus = (typeof ISSUE_STATUSES)[number];

export type IssueStatusColor = 'blue' | 'green' | 'orange' | 'grey';

export const ISSUE_STATUS_COLORS: Record<IssueStatus, IssueStatusColor> = {
  new: 'grey',
  running: 'blue',
  parked: 'orange',
  done: 'green',
};

const STATUS_SET: ReadonlySet<string> = new Set(ISSUE_STATUSES);

function isIssueStatus(status: string): status is IssueStatus {
  return STATUS_SET.has(status);
}

/** Label color for a status string off the wire; grey for anything outside the vocabulary. */
export function issueStatusColor(status: string): IssueStatusColor {
  return isIssueStatus(status) ? ISSUE_STATUS_COLORS[status] : 'grey';
}
