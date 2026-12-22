// Exercise the real React hook with synthetic OAuth responses in a clean local browser.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { spawnSync } = require('node:child_process');
const chrome = process.env.CHROME_PATH || {
  darwin: '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
  win32: path.join(process.env.ProgramFiles || 'C:/Program Files', 'Google/Chrome/Application/chrome.exe'),
}[process.platform] || 'google-chrome';

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'cle-wb-ui-'));
try {
  require('esbuild').buildSync({
    stdin: {
      resolveDir: path.resolve(__dirname, '..'),
      contents: `
        import React from 'react';
        import { createRoot } from 'react-dom/client';
        import { useProviderAccountsPage } from './src/hooks/useProviderAccountsPage';
        window.__TAURI_INTERNALS__ = {
          invoke: async () => null, metadata: { currentWindow: { label: 'main' } }, transformCallback: () => 1,
        };
        const starts = [];
        let page, accept, step = 0;
        const store = { accounts: [], fetchAccounts: async () => {} };
        function Test() {
          page = useProviderAccountsPage({
            platformKey: 'workbuddy', oauthLogPrefix: 'fixture', oauthTabKeys: ['oauth','oauth-intl'],
            exportFilePrefix: 'wb', store, dataService: {}, getDisplayEmail: () => '',
            oauthService: {
              startLogin: async tab => {
                starts.push(tab);
                return { loginId: 'fixture-'+starts.length, verificationUri:'https://example.invalid', expiresIn:600 };
              },
              completeLogin: () => new Promise(resolve => { accept = resolve; }),
              cancelLogin: async () => {},
            },
          });
          return null;
        }
        createRoot(document.getElementById('root')).render(React.createElement(Test));
        const timer = setInterval(() => {
          if (!page) return;
          if (step === 0) {
            page.openAddModal('oauth');
            step++;
          } else if (step === 1 && accept) {
            accept({status:'normal'});
            step++;
          } else if (step === 2 && page.addStatus === 'success') {
            step++;
            setTimeout(() => {
              if (page.oauthPolling || starts.length !== 1) return;
              page.openAddModal('oauth-intl');
              // The previous success timer must not close the next login.
              setTimeout(() => {
                document.getElementById('result').textContent = JSON.stringify({
                  starts, visible: page.showAddModal, polling: page.oauthPolling,
                });
                clearInterval(timer);
              }, 1450);
            }, 200);
          }
        }, 30);
      `,
    },
    bundle: true, define: { 'process.env.NODE_ENV': '"production"' },
    loader: { '.svg': 'dataurl', '.png': 'dataurl' }, outfile: path.join(dir, 'app.js'),
  });
  const html = path.join(dir, 'index.html');
  fs.writeFileSync(html, '<div id="root"></div><pre id="result"></pre><script src="app.js"></script>');
  const run = spawnSync(chrome, [
    '--headless', '--no-first-run', '--disable-background-networking', '--disable-sync', '--disable-extensions',
    '--user-data-dir=' + path.join(dir, 'profile'), '--dump-dom', '--virtual-time-budget=5000', pathToFileURL(html).href,
  ], { encoding: 'utf8', timeout: 30000 });
  if (run.error) throw run.error;
  assert.equal(run.status, 0, run.stderr?.slice(-500));
  const result = run.stdout.match(/<pre id="result">(.+?)<\/pre>/)?.[1];
  assert(result, 'OAuth flow stalled or started a second login after success');
  assert.deepEqual(JSON.parse(result), { starts: ['oauth', 'oauth-intl'], visible: true, polling: true });
  console.log('WorkBuddy OAuth modal: one start per login, new login survives prior success timer.');
} finally {
  fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
}
