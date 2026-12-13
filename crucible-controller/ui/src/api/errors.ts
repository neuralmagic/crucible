// The API's failure bodies are either `{error: string}` (structured AppError/not-found) or a
// plain string (500 text, which names a request id for the controller log). One narrow keeps
// every page's error rendering honest — no String(object) "[object Object]", no eslint-disable.
export function formatError(err: unknown): string {
  if (typeof err === 'string') return err;
  if (typeof err === 'object' && err !== null) {
    if ('error' in err && typeof err.error === 'string') return err.error;
    if (err instanceof Error) return err.message;
    return JSON.stringify(err);
  }
  return 'Unknown error';
}
