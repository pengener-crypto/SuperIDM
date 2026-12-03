// ═══════════════════════════════════════════════════════════════
// SuperIDM Browser Extension — Popup Script
// ═══════════════════════════════════════════════════════════════

const $ = (sel) => document.querySelector(sel);
const $$ = (sel) => document.querySelectorAll(sel);

const DEFAULT_EXTENSIONS = '3GP 7Z AAC ACE AIF ARJ ASF AVI BIN BZ2 DEB DMG DOCX EXE FLAC FLV GZ ISO LZH M4A M4V MKV MOV MP3 MP4 MPG MSI OGG PDF PPTX RAR RPM TAR TORRENT WAV WMA WMV XAPK XLSX ZIP';
const MICROSOFT_STORE_URL = 'https://apps.microsoft.com/detail/XP8M52XFHFS9Z2';
const DIRECT_INSTALLER_URL = 'https://github.com/pengener-crypto/SuperIDM/releases/latest';
const CHROME_STORE_REVIEW_URL = 'https://chromewebstore.google.com/detail/superidm-%E2%80%94-download-accel/hacedobdgfgjhfoldlhiaddmlndkofdo/reviews';
const EDGE_STORE_URL = 'https://microsoftedge.microsoft.com/addons/detail/superidm-%E2%80%94-download-accel/kajmocggiabnnpepieigndpjefjbnjem';
const FIREFOX_AMO_URL = 'https://addons.mozilla.org/firefox/addon/superidm-download-accelerator/reviews/';

// ═══════ i18n Helper (Chrome / Edge / Firefox WebExtension _locales) ═══════
function t(key, fallback) {
  try {
    if (typeof chrome !== 'undefined' && chrome.i18n && typeof chrome.i18n.getMessage === 'function') {
      const msg = chrome.i18n.getMessage(key);
      if (msg) return msg;
    }
  } catch (e) { }
  return fallback !== undefined ? fallback : key;
}

function openExternalTab(url) {
  if (typeof chrome !== 'undefined' && chrome.tabs && typeof chrome.tabs.create === 'function') {
    chrome.tabs.create({ url });
  } else {
    window.open(url, '_blank', 'noopener,noreferrer');
  }
}

function getExtensionStoreReviewUrl() {
  const ua = (navigator.userAgent || '').toLowerCase();
  if (ua.includes('firefox/')) return FIREFOX_AMO_URL;
  if (ua.includes('edg/')) return EDGE_STORE_URL;
  return CHROME_STORE_REVIEW_URL;
}

function applyPopupI18n() {
  try {
    const dir = t('@@bidi_dir', 'ltr');
    document.documentElement.dir = dir === 'rtl' ? 'rtl' : 'ltr';
    if (typeof chrome !== 'undefined' && chrome.i18n && typeof chrome.i18n.getUILanguage === 'function') {
      document.documentElement.lang = chrome.i18n.getUILanguage() || 'en';
    }
  } catch (e) { }

  $$('[data-i18n]').forEach(el => {
    const key = el.getAttribute('data-i18n');
    const translated = t(key, el.textContent);
    if (translated) el.textContent = translated;
  });
  $$('[data-i18n-placeholder]').forEach(el => {
    const key = el.getAttribute('data-i18n-placeholder');
    const translated = t(key, el.getAttribute('placeholder') || '');
    if (translated) el.setAttribute('placeholder', translated);
  });
  $$('[data-i18n-title]').forEach(el => {
    const key = el.getAttribute('data-i18n-title');
    const translated = t(key, el.getAttribute('title') || '');
    if (translated) el.setAttribute('title', translated);
  });
}
applyPopupI18n();

function applyPopupTheme(theme) {
  const isLight = theme === 'light';
  document.documentElement.classList.toggle('light', isLight);
  const moon = $('#themeIconMoon');
  const sun = $('#themeIconSun');
  if (moon) moon.style.display = isLight ? 'none' : '';
  if (sun) sun.style.display = isLight ? '' : 'none';
}

const btnThemeToggle = $('#btnThemeToggle');
if (btnThemeToggle) {
  btnThemeToggle.addEventListener('click', () => {
    const nextTheme = document.documentElement.classList.contains('light') ? 'dark' : 'light';
    applyPopupTheme(nextTheme);
    chrome.runtime.sendMessage({
      type: 'update_settings',
      settings: { theme: nextTheme },
      rulesEdited: true
    });
  });
}

// ═══════ Tab Switching ═══════
$$('.popup-tab').forEach(tabBtn => {
  tabBtn.addEventListener('click', () => {
    $$('.popup-tab').forEach(b => b.classList.remove('active'));
    $$('.tab-pane').forEach(p => p.classList.remove('active'));

    tabBtn.classList.add('active');
    const targetId = tabBtn.getAttribute('data-target');
    const targetPane = $(`#${targetId}`);
    if (targetPane) targetPane.classList.add('active');
  });
});

// ═══════ Status & Offline Banner ═══════
function updateStatus(connected) {
  const badge = $('#statusBadge');
  const text = $('#statusText');
  const chip = $('#footerChip');
  const banner = $('#offlineBanner');
  const isOnline = Boolean(connected);
  if (isOnline) {
    badge.className = 'status-badge connected';
    text.textContent = t('statusConnected', 'Connected');
    if (chip) chip.textContent = t('footerReady', 'Engine Sync Ready');
  } else {
    badge.className = 'status-badge disconnected';
    text.textContent = t('statusOffline', 'Offline');
    if (chip) chip.textContent = t('footerOpenApp', 'Open SuperIDM App');
  }
  if (banner) {
    banner.classList.toggle('hidden', isOnline);
  }
}

function forceRefreshConnection(onDone) {
  const text = $('#statusText');
  if (text) text.textContent = t('statusConnecting', 'Connecting...');
  chrome.runtime.sendMessage({ type: 'get_status', force: true }, (resp) => {
    const ok = !chrome.runtime.lastError && Boolean(resp && resp.connected);
    updateStatus(ok);
    if (typeof onDone === 'function') onDone(ok);
  });
}

const statusBadgeEl = $('#statusBadge');
if (statusBadgeEl) {
  statusBadgeEl.addEventListener('click', () => forceRefreshConnection());
}

const btnDownloadDesktopApp = $('#btnDownloadDesktopApp');
if (btnDownloadDesktopApp) {
  btnDownloadDesktopApp.addEventListener('click', () => openExternalTab(MICROSOFT_STORE_URL));
}

const btnDirectInstaller = $('#btnDirectInstaller');
if (btnDirectInstaller) {
  btnDirectInstaller.addEventListener('click', () => openExternalTab(DIRECT_INSTALLER_URL));
}

const btnRateExtension = $('#btnRateExtension');
if (btnRateExtension) {
  btnRateExtension.addEventListener('click', () => openExternalTab(getExtensionStoreReviewUrl()));
}

const btnRetryConnect = $('#btnRetryConnect');
if (btnRetryConnect) {
  btnRetryConnect.addEventListener('click', () => {
    btnRetryConnect.disabled = true;
    btnRetryConnect.textContent = t('offlineBtnChecking', 'Checking...');
    forceRefreshConnection(() => {
      btnRetryConnect.disabled = false;
      btnRetryConnect.textContent = t('offlineBtnRetry', 'Retry');
    });
  });
}

// ═══════ Settings Management ═══════
let initialLoadedToken = '';

function isHostInList(rawUrl, domains) {
  if (!rawUrl) return false;
  try {
    const host = new URL(rawUrl).hostname.toLowerCase();
    return domains.some(d => host === d || host.endsWith('.' + d));
  } catch (e) {
    return false;
  }
}

function checkHostPermissions() {
  const permBanner = $('#permBanner');
  if (!permBanner || !chrome.permissions || typeof chrome.permissions.contains !== 'function') return;
  try {
    chrome.permissions.contains({ origins: ['<all_urls>'] }, (granted) => {
      if (chrome.runtime.lastError) return;
      permBanner.classList.toggle('hidden', Boolean(granted));
    });
  } catch (e) { }
}

const btnGrantHostPerm = $('#btnGrantHostPerm');
if (btnGrantHostPerm) {
  btnGrantHostPerm.addEventListener('click', () => {
    if (!chrome.permissions || typeof chrome.permissions.request !== 'function') return;
    chrome.permissions.request({ origins: ['<all_urls>'] }, (granted) => {
      if (chrome.runtime.lastError) return;
      const permBanner = $('#permBanner');
      if (permBanner) permBanner.classList.toggle('hidden', Boolean(granted));
    });
  });
}
checkHostPermissions();

function loadSettings(settings) {
  if (!settings) return;
  if (settings.theme === 'light' || settings.theme === 'dark') {
    applyPopupTheme(settings.theme);
  }
  if ($('#togClickIntercept')) $('#togClickIntercept').checked = settings.interceptClicks !== false;
  if ($('#togIntercept')) $('#togIntercept').checked = settings.interceptDownloads !== false;
  if ($('#togGrabber')) $('#togGrabber').checked = settings.showVideoGrabber !== false;
  if ($('#togSniff')) $('#togSniff').checked = settings.sniffMedia !== false;
  if ($('#minSize')) $('#minSize').value = (settings.minFileSizeMB !== undefined && settings.minFileSizeMB !== null) ? settings.minFileSizeMB : 1;

  if ($('#fileExtsInput')) {
    $('#fileExtsInput').value = settings.fileExtensions !== undefined ? settings.fileExtensions : DEFAULT_EXTENSIONS;
  }
  if ($('#excludedDomainsInput')) {
    $('#excludedDomainsInput').value = settings.excludedDomains || '';
  }

  chrome.storage.local.get('superidm_rpc_token', (data) => {
    if (chrome.runtime.lastError) return;
    initialLoadedToken = (data && data.superidm_rpc_token) ? String(data.superidm_rpc_token) : '';
    if (initialLoadedToken && $('#tokenInput')) {
      $('#tokenInput').value = initialLoadedToken;
    }
  });
}

function gatherToggleSettings() {
  return {
    interceptClicks: $('#togClickIntercept') ? $('#togClickIntercept').checked : true,
    interceptDownloads: $('#togIntercept') ? $('#togIntercept').checked : true,
    showVideoGrabber: $('#togGrabber') ? $('#togGrabber').checked : true,
    sniffMedia: $('#togSniff') ? $('#togSniff').checked : true,
    minFileSizeMB: (() => {
      const n = parseInt($('#minSize')?.value, 10);
      return Number.isFinite(n) && n >= 0 ? n : 1;
    })()
  };
}

function gatherAllSettings() {
  return Object.assign(gatherToggleSettings(), {
    fileExtensions: $('#fileExtsInput') ? $('#fileExtsInput').value.trim() : DEFAULT_EXTENSIONS,
    excludedDomains: $('#excludedDomainsInput')?.value.trim() || ''
  });
}

function saveToggleSettings() {
  chrome.runtime.sendMessage({
    type: 'update_settings',
    settings: gatherToggleSettings()
  });
}

function saveAllSettings() {
  const currentSettings = gatherAllSettings();
  const token = $('#tokenInput')?.value.trim() || '';
  // Only mark tokenChanged when user actually modified the token field (avoids spurious WS disconnect/wipe)
  const tokenActuallyChanged = Boolean(token && token !== initialLoadedToken);
  if (tokenActuallyChanged) {
    initialLoadedToken = token;
  }

  chrome.runtime.sendMessage({
    type: 'update_settings',
    settings: currentSettings,
    token: tokenActuallyChanged ? token : undefined,
    tokenChanged: tokenActuallyChanged,
    rulesEdited: true
  });
}

// Instant save on toggle switches (does NOT resend stale Rules textareas)
['togClickIntercept', 'togIntercept', 'togGrabber', 'togSniff', 'minSize'].forEach(id => {
  const el = $(`#${id}`);
  if (el) {
    el.addEventListener('change', () => {
      saveToggleSettings();
    });
  }
});

// Explicit save button on Rules tab
const saveRulesBtn = $('#saveRulesBtn');
if (saveRulesBtn) {
  saveRulesBtn.addEventListener('click', () => {
    saveAllSettings();
    const orig = t('btnSaveSettings', 'Save Settings');
    saveRulesBtn.textContent = t('btnSaved', 'Saved!') + ' ✅';
    saveRulesBtn.style.background = '#00e676';
    setTimeout(() => {
      saveRulesBtn.textContent = orig;
      saveRulesBtn.style.background = '';
    }, 1800);
  });
}

// Reset file extensions to defaults
const resetExtsBtn = $('#resetExtsBtn');
if (resetExtsBtn) {
  resetExtsBtn.addEventListener('click', () => {
    if ($('#fileExtsInput')) {
      $('#fileExtsInput').value = DEFAULT_EXTENSIONS;
      saveAllSettings();
    }
  });
}

// ═══════ Quick Download ═══════
const dlBtn = $('#dlBtn');
const urlInput = $('#urlInput');

if (dlBtn && urlInput) {
  dlBtn.addEventListener('click', () => {
    let url = urlInput.value.trim();
    if (!url) return;
    if (!/^https?:\/\//i.test(url)) {
      if (/^[a-z][a-z0-9+.-]*:/i.test(url)) {
        const chip = $('#footerChip');
        if (chip) chip.textContent = '❌ ' + t('msgOnlyHttp', 'Only HTTP/HTTPS URLs supported');
        return;
      }
      url = 'https://' + url;
    }
    chrome.tabs.query({ active: true, currentWindow: true }, (tabs) => {
      const activeTab = (!chrome.runtime.lastError && tabs && tabs[0]) ? tabs[0] : null;
      const cookieCtx = activeTab
        ? { tabId: activeTab.id, storeId: activeTab.cookieStoreId, incognito: Boolean(activeTab.incognito) }
        : undefined;
      chrome.runtime.sendMessage({ type: 'download', url, cookieCtx }, (resp) => {
        const chip = $('#footerChip');
        if (!chrome.runtime.lastError && resp && resp.ok) {
          urlInput.value = '';
          urlInput.placeholder = '✅ ' + t('msgSentToApp', 'Sent to SuperIDM!');
          if (chip) chip.textContent = t('msgSentToApp', 'Sent to SuperIDM!');
          setTimeout(() => { urlInput.placeholder = t('phPasteUrl', 'Paste URL here...'); }, 2000);
        } else {
          const errMsg = (!chrome.runtime.lastError && resp && resp.error) ? resp.error : t('msgNotRunning', 'SuperIDM is not running');
          if (/not running/i.test(errMsg)) {
            updateStatus(false);
          }
          if (chip) chip.textContent = '❌ ' + errMsg.slice(0, 34);
          const origVal = urlInput.value;
          urlInput.value = '';
          urlInput.placeholder = '❌ ' + errMsg;
          setTimeout(() => {
            urlInput.placeholder = t('phPasteUrl', 'Paste URL here...');
            if (!urlInput.value) urlInput.value = origVal;
          }, 2500);
        }
      });
    });
  });

  urlInput.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') dlBtn.click();
  });
}

// ═══════ Detected Media List ═══════
function renderMedia(mediaList) {
  const container = $('#mediaList');
  const count = $('#mediaCount');
  if (!container || !count) return;

  count.textContent = mediaList.length;

  if (mediaList.length === 0) {
    container.textContent = '';
    const empty = document.createElement('div');
    empty.className = 'media-empty';
    empty.textContent = t('mediaEmpty', 'No media detected on this tab');
    container.appendChild(empty);
    return;
  }

  container.textContent = '';
  mediaList.forEach(m => {
    const item = document.createElement('div');
    item.className = 'media-item';

    let shortUrl = m.url;
    try {
      const urlObj = new URL(m.url);
      shortUrl = urlObj.pathname.split('/').pop() || urlObj.hostname;
    } catch (e) { }

    const info = document.createElement('div');
    info.className = 'media-info';
    const nameEl = document.createElement('div');
    nameEl.className = 'media-name';
    nameEl.title = m.url;
    nameEl.textContent = shortUrl;
    const typeEl = document.createElement('div');
    typeEl.className = 'media-type';
    const kindLabel = m.kind === 'manifest' ? t('mediaStreamLabel', 'Stream (HLS/DASH)') : (m.type || 'media');
    const sizeLabel = m.size > 0 ? ' · ' + (m.size >= 1073741824 ? (m.size / 1073741824).toFixed(2) + ' GB' : (m.size / 1048576).toFixed(1) + ' MB') : '';
    typeEl.textContent = kindLabel + sizeLabel;
    info.appendChild(nameEl);
    info.appendChild(typeEl);
    item.appendChild(info);

    const btn = document.createElement('button');
    btn.className = 'media-dl-btn';
    const dlLabel = t('btnDlShort', 'DL');
    btn.textContent = dlLabel;
    btn.addEventListener('click', () => {
      btn.textContent = '⏳';
      chrome.tabs.query({ active: true, currentWindow: true }, (tabs) => {
        const activeTab = tabs && tabs[0];
        const tabUrl = activeTab?.url || '';
        const rawTitle = (activeTab?.title || '')
          .replace(/^\(\d+\)\s*/, '')
          .replace(/^\[\d+\]\s*/, '')
          .replace(/\s*•\s*Instagram.*$/i, '')
          .replace(/\s*[-|–—]\s*(Instagram|YouTube|Facebook|TikTok).*$/i, '')
          .trim();

        const PLATFORM_HOSTS = ['instagram.com', 'instagr.am', 'tiktok.com', 'youtube.com', 'youtu.be', 'facebook.com', 'fb.watch', 'twitter.com', 'x.com', 'vimeo.com'];
        const isPlatform = isHostInList(tabUrl, PLATFORM_HOSTS);
        const isInstagramCdn = isHostInList(m.url, ['cdninstagram.com']) || (isHostInList(m.url, ['fbcdn.net']) && isHostInList(tabUrl, ['instagram.com']));
        const cookieCtx = activeTab
          ? { tabId: activeTab.id, storeId: activeTab.cookieStoreId, incognito: Boolean(activeTab.incognito) }
          : undefined;

        const isManifest = m.kind === 'manifest' || /\.(m3u8|mpd)(\?|#|$)/i.test(m.url);

        let sendPayload;
        if (isPlatform || isInstagramCdn) {
          const targetUrl = (tabUrl && /^https?:/i.test(tabUrl)) ? tabUrl : m.url;
          const cleanTitle = (rawTitle && !/^(Instagram|YouTube|Facebook|TikTok|video)$/i.test(rawTitle)) ? `${rawTitle}.mp4` : undefined;
          sendPayload = {
            type: 'download_video',
            url: targetUrl,
            filename: cleanTitle,
            format: 'bestvideo+bestaudio/best',
            referrer: tabUrl,
            cookieCtx
          };
        } else if (isManifest) {
          // HLS / DASH manifests are not files: the media engine has to stitch the segments
          const safeTitle = rawTitle.replace(/[\\/:*?"<>|\r\n\t]+/g, ' ').replace(/\s+/g, ' ').trim();
          sendPayload = {
            type: 'download_video',
            url: m.url,
            filename: safeTitle ? `${safeTitle}.mp4` : undefined,
            format: 'bestvideo+bestaudio/best',
            referrer: tabUrl,
            cookieCtx
          };
        } else {
          sendPayload = {
            type: 'download',
            url: m.url,
            filename: shortUrl,
            referrer: tabUrl,
            cookieCtx
          };
        }

        chrome.runtime.sendMessage(sendPayload, (resp) => {
          btn.textContent = (!chrome.runtime.lastError && resp && resp.ok) ? '✅' : '❌';
          setTimeout(() => { btn.textContent = dlLabel; }, 1500);
        });
      });
    });

    item.appendChild(btn);
    container.appendChild(item);
  });
}

// ═══════ Init ═══════
// Hydrate saved theme immediately from local storage (zero flash before RPC sync)
try {
  chrome.storage.local.get('superidm_settings', (data) => {
    if (!chrome.runtime.lastError && data && data.superidm_settings && data.superidm_settings.theme) {
      applyPopupTheme(data.superidm_settings.theme);
    }
  });
} catch (e) {}

chrome.runtime.sendMessage({ type: 'get_status', syncRules: true }, (resp) => {
  if (chrome.runtime.lastError || !resp) {
    updateStatus(false);
    return;
  }
  updateStatus(resp.connected);
  if (resp.settings) loadSettings(resp.settings);
});

chrome.runtime.sendMessage({ type: 'get_tab_media' }, (resp) => {
  if (chrome.runtime.lastError) return;
  if (resp && resp.media) renderMedia(resp.media);
});

chrome.runtime.onMessage.addListener((msg) => {
  if (msg.type === 'status') updateStatus(msg.connected);
  if (msg.type === 'settings_update' && msg.settings) loadSettings(msg.settings);
});

if (chrome.storage && chrome.storage.onChanged) {
  chrome.storage.onChanged.addListener((changes, area) => {
    if (area === 'local' && changes.superidm_rpc_token && $('#tokenInput')) {
      $('#tokenInput').value = changes.superidm_rpc_token.newValue || '';
    }
    if (area === 'local' && changes.superidm_settings && changes.superidm_settings.newValue) {
      loadSettings(changes.superidm_settings.newValue);
    }
  });
}
