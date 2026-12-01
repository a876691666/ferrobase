// Local fake OAuth2/OIDC provider for the differential compatibility suite.
//
// The suite must not depend on any external network, so provider-specific
// user-info mapping is exercised against this in-process HTTP server. The Go
// oracle and Ferrobase are both configured (through the collection's
// `oauth2.providers` entry: `tokenURL` / `userInfoURL` overrides) to talk to
// `http://127.0.0.1:<port>`; everything the provider asserts (client
// authentication, PKCE/redirect params, required provider headers) is
// deterministic.
//
// The token endpoint returns `access_token = "at-<code>"`; the user-info
// endpoint answers with the profile registered for that code. Special codes
// model provider failure modes (bad token response, non-JSON user info, ...).

import http from 'node:http';

/** One-pixel PNG used by the avatar-download cases. */
const AVATAR_PNG = Buffer.from(
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==',
  'base64',
);

/**
 * Profiles returned by `/userinfo`-shaped endpoints, keyed by the token code
 * (the `code` field of `auth-with-oauth2`). `token` codes and profile codes are
 * the same string so the suite can name one identifier per case.
 */
const PROFILES = {
  // OIDC (typed struct: sub/name/preferred_username/picture/email/email_verified).
  'oidc-profile': {
    sub: 'oidc-user-1',
    name: 'OIDC User',
    preferred_username: 'oidcuser',
    email: 'oidc@example.com',
    email_verified: true,
  },
  'oidc-unverified': {
    sub: 'oidc-user-2',
    name: 'Unverified User',
    preferred_username: 'unverified',
    email: 'unverified@example.com',
    email_verified: false,
  },
  'oidc-bad-email': {
    sub: 'oidc-user-3',
    name: 'Bad Email User',
    email: 'not-an-email',
    email_verified: true,
  },
  'oidc-string-verified': {
    sub: 'oidc-user-4',
    name: 'String Verified User',
    email: 'stringverified@example.com',
    email_verified: 'true',
  },
  'oidc-typed-id': {
    sub: 12345,
    name: 'Typed Id User',
    email: 'typedid@example.com',
    email_verified: true,
  },
  'oidc-no-id': {
    name: 'No Id User',
    email: 'noid@example.com',
    email_verified: true,
  },
  'oidc-avatar-fail': {
    sub: 'oidc-user-5',
    name: 'Avatar Fail User',
    email: 'avatarfail@example.com',
    email_verified: true,
    picture: 'https://127.0.0.1:1/unreachable.png',
  },
  // Form-encoded token response: the token code is also the profile code, so a
  // successful exchange continues to the user-info endpoint.
  'form-token': {
    sub: 'form-token-user',
    name: 'Form Token User',
    preferred_username: 'formtokenuser',
    email: 'formtoken@example.com',
    email_verified: true,
  },
  // JSON token response with `expires_in` serialized as a string.
  'string-expiry': {
    sub: 'string-expiry-user',
    name: 'String Expiry User',
    preferred_username: 'stringexpiryuser',
    email: 'stringexpiry@example.com',
    email_verified: true,
  },
  // Token response without `expires_in` (no `expiry` in the auth meta).
  'no-expiry': {
    sub: 'no-expiry-user',
    name: 'No Expiry User',
    preferred_username: 'noexpiryuser',
    email: 'noexpiry@example.com',
    email_verified: true,
  },
  // Google (typed struct: sub/name/picture/email/email_verified).
  'google-profile': {
    sub: 'google-user-1',
    name: 'Google User',
    picture: '',
    email: 'google@example.com',
    email_verified: true,
  },
  // GitHub (int64 id + `/emails` re-fetch).
  'github-profile': {
    id: 424242,
    name: 'GitHub User',
    login: 'githubuser',
    avatar_url: '',
    email: 'github-userinfo@example.com',
    'github-emails': [
      { email: 'github@example.com', verified: true, primary: true },
      { email: 'other@example.com', verified: true, primary: false },
    ],
  },
  'github-unverified-email': {
    id: 424243,
    name: 'GitHub Unverified',
    login: 'githubunverified',
    avatar_url: '',
    'github-emails': [{ email: 'github@example.com', verified: false, primary: true }],
  },
  // Notion (nested `bot.owner.user`).
  'notion-profile': {
    id: 'bot-id-not-the-user',
    name: 'Bot Name',
    avatar_url: 'https://bot.example.com/bot.png',
    bot: {
      owner: {
        type: 'user',
        user: {
          id: 'notion-user-1',
          name: 'Notion User',
          avatar_url: '',
          person: { email: 'notion@example.com' },
        },
      },
      workspace_name: 'Workspace',
    },
  },
  // Twitch (`data[0]`).
  'twitch-profile': {
    data: [
      {
        id: 'twitch-user-1',
        login: 'twitchuser',
        display_name: 'Twitch User',
        email: 'twitch@example.com',
        profile_image_url: '',
      },
    ],
  },
  'twitch-empty': { data: [] },
  // Microsoft Graph (`id`/`displayName`/`mail`).
  'microsoft-profile': {
    id: 'microsoft-user-1',
    displayName: 'Microsoft User',
    mail: 'microsoft@example.com',
    userPrincipalName: 'microsoft@example.onmicrosoft.com',
  },
};

class FakeProviderError extends Error {}

function sendJson(res, status, payload, headers = {}) {
  const text = JSON.stringify(payload);
  res.writeHead(status, {
    'content-type': 'application/json',
    'content-length': Buffer.byteLength(text),
    ...headers,
  });
  res.end(text);
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    let body = '';
    req.setEncoding('utf8');
    req.on('data', (chunk) => (body += chunk));
    req.on('end', () => resolve(body));
    req.on('error', reject);
  });
}

function formValues(body) {
  return new URLSearchParams(body);
}

/**
 * Starts the fake provider on an ephemeral loopback port.
 *
 * @returns {Promise<{baseUrl: string, close: () => Promise<void>, requests: Array<object>}>}
 */
export async function startFakeOAuth2Provider() {
  const requests = [];
  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url ?? '/', `http://${req.headers.host ?? '127.0.0.1'}`);
    requests.push({ method: req.method, path: url.pathname, headers: req.headers });

    try {
      if (req.method === 'POST' && url.pathname === '/token') {
        const body = await readBody(req);
        const form = formValues(body);
        const code = form.get('code') ?? '';

        // Go's oauth2.Config.Exchange (AuthStyleAutoDetect) and Ferrobase both
        // authenticate confidential clients with HTTP Basic. Anything else is a
        // contract break the suite should surface.
        const auth = req.headers.authorization ?? '';
        const expected = `Basic ${Buffer.from('compat-client:compat-secret').toString('base64')}`;
        if (auth !== expected) {
          sendJson(res, 401, {
            error: 'invalid_client',
            error_description: 'expected HTTP Basic client authentication',
          });
          return;
        }
        if (form.get('grant_type') !== 'authorization_code' || !code) {
          sendJson(res, 400, { error: 'invalid_request' });
          return;
        }

        switch (code) {
          case 'bad-token':
            sendJson(res, 400, { error: 'invalid_grant', error_description: 'bad code' });
            return;
          case 'server-token':
            sendJson(res, 500, { error: 'server_error' });
            return;
          case 'empty-token':
            sendJson(res, 200, {});
            return;
          case 'error-token':
            // GitHub-style 200 with an `error` field and no access token.
            sendJson(res, 200, { error: 'bad_verification_code' });
            return;
          case 'form-token': {
            const text = 'access_token=at-form-token&token_type=Bearer&expires_in=3600';
            res.writeHead(200, {
              'content-type': 'application/x-www-form-urlencoded',
              'content-length': Buffer.byteLength(text),
            });
            res.end(text);
            return;
          }
          case 'no-expiry':
            sendJson(res, 200, { access_token: `at-${code}`, token_type: 'Bearer' });
            return;
          case 'string-expiry':
            sendJson(res, 200, {
              access_token: `at-${code}`,
              token_type: 'Bearer',
              expires_in: '3600',
            });
            return;
          default:
            sendJson(res, 200, {
              access_token: `at-${code}`,
              token_type: 'Bearer',
              refresh_token: `rt-${code}`,
              expires_in: 3600,
            });
            return;
        }
      }

      if (req.method === 'GET' && url.pathname.endsWith('/emails')) {
        const token = (req.headers.authorization ?? '').replace(/^Bearer\s+/i, '');
        const code = token.replace(/^at-/, '');
        const profile = PROFILES[code];
        if (!profile) {
          sendJson(res, 400, { message: `unknown token ${token}` });
          return;
        }
        sendJson(res, 200, profile['github-emails'] ?? []);
        return;
      }

      if (
        req.method === 'GET' &&
        (url.pathname.endsWith('/user') || url.pathname.endsWith('/userinfo'))
      ) {
        const token = (req.headers.authorization ?? '').replace(/^Bearer\s+/i, '');
        const code = token.replace(/^at-/, '');
        if (code === 'userinfo-401') {
          sendJson(res, 401, { message: 'unauthorized' });
          return;
        }
        if (code === 'userinfo-bad-json') {
          const text = 'not json';
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(text);
          return;
        }
        if (url.pathname.startsWith('/notion/') && !req.headers['notion-version']) {
          sendJson(res, 400, { message: 'missing Notion-Version header' });
          return;
        }
        if (url.pathname.startsWith('/twitch/') && req.headers['client-id'] !== 'compat-client') {
          sendJson(res, 400, { message: 'missing or invalid Client-Id header' });
          return;
        }
        const profile = PROFILES[code];
        if (!profile) {
          sendJson(res, 400, { message: `unknown token ${token}` });
          return;
        }
        sendJson(res, 200, profile);
        return;
      }

      if (req.method === 'GET' && url.pathname === '/avatar.png') {
        res.writeHead(200, { 'content-type': 'image/png', 'content-length': AVATAR_PNG.length });
        res.end(AVATAR_PNG);
        return;
      }

      sendJson(res, 404, { message: 'not found' });
    } catch (error) {
      if (error instanceof FakeProviderError) {
        sendJson(res, 500, { message: error.message });
        return;
      }
      sendJson(res, 500, { message: String(error?.message ?? error) });
    }
  });

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  const address = server.address();
  const baseUrl = `http://127.0.0.1:${address.port}`;

  return {
    baseUrl,
    requests,
    close: () =>
      new Promise((resolve) => {
        server.closeAllConnections?.();
        server.close(() => resolve());
      }),
  };
}