const CACHE_NAME = 'mudroom-web-shell-dev';
const SHELL_ASSETS = [
  './',
  './index.html',
  './styles.css',
  './photo.css',
  './edit.css',
  './manifest.webmanifest',
  './icon.svg',
  './icon-192.png',
  './icon-512.png',
  './icon-512-maskable.png',
  './apple-touch-icon.png',
  './favicon.ico',
  './src/app.js',
  './src/bridge.js',
  './src/dom.js',
  './src/icons.js',
  './src/menu.js',
  './src/state.js',
  './src/components/index.js',
  './src/components/controls.js',
  './src/components/fader.js',
  './src/loupe.js',
  './src/views/onboarding.js',
  './src/views/backoffice.js',
  './src/views/io.js',
  './src/views/catalog.js',
  './src/views/edit.js',
  './src/views/people.js',
  './src/views/proposals.js',
  './src/views/ai.js',
  './src/views/settings.js',
];

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches
      .open(CACHE_NAME)
      .then((cache) =>
        Promise.allSettled(
          SHELL_ASSETS.map((url) =>
            cache.add(new Request(url, { credentials: 'include', cache: 'no-cache' }))
          )
        )
      )
      .then(() => self.skipWaiting())
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys
            .filter(
              (key) =>
                (key.startsWith('mudroom-web-shell-') && key !== CACHE_NAME) ||
                key.startsWith('mudroom-ui-shell-')
            )
            .map((key) => caches.delete(key))
        )
      )
      .then(() => self.clients.claim())
  );
});

self.addEventListener('fetch', (event) => {
  const req = event.request;
  if (req.method !== 'GET') return;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  if (
    url.pathname.startsWith('/api/') ||
    url.pathname === '/healthz' ||
    url.pathname === '/events'
  ) {
    return;
  }

  const netReq =
    req.cache === 'only-if-cached'
      ? req
      : req.mode === 'navigate'
        ? new Request(req.url, { cache: 'no-cache', credentials: 'same-origin' })
        : new Request(req, { cache: 'no-cache' });

  event.respondWith(
    fetch(netReq)
      .then((resp) => {
        if (resp && resp.ok && !resp.redirected && resp.type === 'basic') {
          const copy = resp.clone();
          caches.open(CACHE_NAME).then((cache) => cache.put(req, copy)).catch(() => {});
        }
        return resp;
      })
      .catch(() =>
        caches.match(req).then((hit) => {
          if (hit) return hit;
          if (req.mode === 'navigate') return caches.match('./');
          return Response.error();
        })
      )
  );
});
