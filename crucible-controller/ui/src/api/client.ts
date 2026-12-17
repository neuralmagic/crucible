import createClient from 'openapi-fetch';
import createQueryHook from 'openapi-react-query';
import type { paths } from './schema.d';
import { ACT_AS_HEADER, actAsHeaders, actAsRefused, currentActAs, forgetActAs, refusalReason } from '../actAs';
import { isSessionExpired, redirectToSignIn } from './session';

const client = createClient<paths>({ baseUrl: '/' });

// Every typed endpoint speaks JSON, so an ok-but-HTML body can only be the sign-in page; catch
// it here (plus plain 401s) so no page ever parses or renders it.
client.use({
  onRequest({ request }) {
    const team = currentActAs();
    if (team !== null) request.headers.set(ACT_AS_HEADER, team);
    return request;
  },
  async onResponse({ response }) {
    const contentType = response.headers.get('content-type') ?? '';
    if (isSessionExpired(response) || (response.ok && contentType.includes('text/html'))) {
      redirectToSignIn();
      throw new Error('session expired, redirecting to sign-in');
    }
    if (actAsRefused(response)) forgetActAs(await refusalReason(response));
    return undefined;
  },
});

export const $api = createQueryHook(client);

/// The same typed client the hooks are built on, for the rare read that must NOT touch the query
/// cache — fetching the version that overtook a save would otherwise reload the editor's buffers
/// out from under the writer.
export const apiClient = client;

async function rawFetch(url: string): Promise<Response> {
  const res = await fetch(url, { headers: actAsHeaders() });
  if (isSessionExpired(res)) {
    redirectToSignIn();
    throw new Error('session expired, redirecting to sign-in');
  }
  if (actAsRefused(res)) forgetActAs(await refusalReason(res));
  return res;
}

/// Fetch a whitelisted run artifact (`session.jsonl` | `RESULTS.md` | `summary.json` | `diffs/<file>`)
/// as raw text. The proxy streams bytes with no JSON schema, so the typed client gives no shape here —
/// a plain text fetch is the honest model. `path` segments are already-safe artifact names; only the
/// run id can hold odd characters, so just it is encoded (the `diffs/` slash must survive).
export async function fetchArtifact(runId: string, path: string): Promise<string> {
  const res = await rawFetch(`/api/runs/${encodeURIComponent(runId)}/artifacts/${path}`);
  if (!res.ok) {
    throw new Error(`artifact ${path}: ${res.status} ${res.statusText}`);
  }
  return res.text();
}

/// One captured run file's content, by the key `/api/runs/{run_id}/files` listed it under. The key
/// holds task brackets and slashes, so every segment is encoded and rejoined.
export async function fetchRunFile(runId: string, key: string): Promise<string> {
  const encodedKey = key.split('/').map(encodeURIComponent).join('/');
  const res = await rawFetch(`/api/runs/${encodeURIComponent(runId)}/files/${encodedKey}`);
  if (!res.ok) {
    throw new Error(`run file ${key}: ${res.status} ${res.statusText}`);
  }
  return res.text();
}

/// One captured run file's bytes, tagged with the media type its name implies. The endpoint serves
/// every capture as an octet stream, so a viewer that renders the bytes as an image applies the type
/// itself rather than leaving the browser to sniff it.
export async function fetchRunFileBlob(
  runId: string,
  key: string,
  mediaType: string,
): Promise<Blob> {
  const encodedKey = key.split('/').map(encodeURIComponent).join('/');
  const res = await rawFetch(`/api/runs/${encodeURIComponent(runId)}/files/${encodedKey}`);
  if (!res.ok) {
    throw new Error(`run file ${key}: ${res.status} ${res.statusText}`);
  }
  return new Blob([await res.arrayBuffer()], { type: mediaType });
}

