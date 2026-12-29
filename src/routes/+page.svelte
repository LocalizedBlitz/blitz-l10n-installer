<script lang="ts">
  import HomeTab from "$lib/HomeTab.svelte";
  import SettingsTab from "$lib/SettingsTab.svelte";
  import AboutTab from "$lib/AboutTab.svelte";
  import { getTranslation, type Language } from "$lib/i18n";
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";

  interface AppUpdateInfo {
    version: string;
    path: string;
  }

  let activeTab: number = $state(0);
  let settingsRefreshKey: number = $state(0);
  let lang: Language = $state('zh_CN');
  let theme: 'light' | 'dark' = $state('light');

  let gBlitzPaths: string[] = $state([]);
  let gRunningStates: Record<string, boolean> = $state({});

  let appVersion: string = $state('');
  let appUpdateInfo: AppUpdateInfo | null = $state(null);
  let checkingAppUpdate: boolean = $state(false);
  let downloadingAppUpdate: boolean = $state(false);
  let appUpdateDownloadPercent: number = $state(0);
  let showUpdateModal: boolean = $state(false);
  let updateModalError: string | null = $state(null);

  let key = $state(0);

  function t(keyStr: string, params?: Record<string, string>): string {
    return getTranslation(keyStr, lang, params);
  }

  async function checkAppUpdate(isStartup = false) {
    checkingAppUpdate = true;
    try {
      const result = await invoke<AppUpdateInfo | null>('check_lbi_update');
      appUpdateInfo = result;
      if (isStartup && result) {
        showUpdateModal = true;
      }
    } catch (e) {
      appUpdateInfo = null;
      if (!isStartup) {
        throw e;
      }
    } finally {
      checkingAppUpdate = false;
    }
  }

  async function startAppUpdate() {
    if (!appUpdateInfo || downloadingAppUpdate) return;
    downloadingAppUpdate = true;
    appUpdateDownloadPercent = 0;
    updateModalError = null;
    try {
      await invoke('download_and_install_update', { downloadUrl: appUpdateInfo.path });
    } catch (e) {
      downloadingAppUpdate = false;
      updateModalError = t('error.update_download_failed');
      throw e;
    }
  }

  function dismissUpdateModal() {
    if (!downloadingAppUpdate) {
      showUpdateModal = false;
      updateModalError = null;
    }
  }

  async function checkRunning() {
    for (const p of gBlitzPaths) {
      try {
        gRunningStates[p] = await invoke<boolean>('is_app_running', { installPath: p });
      } catch {
        gRunningStates[p] = false;
      }
    }
  }

  let runningPollTimer: ReturnType<typeof setInterval> | null = null;
  $effect(() => {
    checkRunning();
    runningPollTimer = setInterval(checkRunning, 5000);
    return () => { if (runningPollTimer) { clearInterval(runningPollTimer); runningPollTimer = null; } };
  });

  function onPathsChange(paths: string[]) {
    gBlitzPaths = paths;
  }

  async function onRefreshRunning() {
    await checkRunning();
  }

  function applyWindowTheme(t: 'light' | 'dark') {
    try { invoke('set_window_theme', { theme: t }); } catch {}
  }

  async function loadConfig() {
    try {
      const langCode = await invoke<string>('resolve_initial_language');
      lang = langCode as Language;
      const config = await invoke<{ language: string; theme: string; blitz_paths: string[] }>('get_app_config');
      if (config.language) {
        lang = config.language as Language;
      }
      if (config.theme === 'dark') {
        theme = 'dark';
      }
      if (config.blitz_paths) {
        gBlitzPaths = config.blitz_paths;
      }
      applyWindowTheme(theme);
    } catch {
      lang = 'en';
    }
  }

  function onLangChange(newLang: Language) {
    lang = newLang;
    key++;
  }

  async function onThemeToggle() {
    const next = theme === 'dark' ? 'light' : 'dark';
    theme = next;
    applyWindowTheme(next);
    try {
      const config = await invoke<{ language: string; theme: string }>('get_app_config');
      config.theme = next;
      await invoke('save_app_config', { appConfig: config });
    } catch {}
  }

  $effect(() => {
    document.documentElement.setAttribute('data-theme', theme);
    applyWindowTheme(theme);
  });

  $effect(() => {
    loadConfig();
  });

  let appUpdateInitialized = false;
  $effect(() => {
    if (!appUpdateInitialized) {
      appUpdateInitialized = true;
      invoke<string>('get_app_version')
        .then((v) => { appVersion = v; })
        .catch(() => { appVersion = '0.0.0'; });
      checkAppUpdate(true);
    }
  });

  $effect(() => {
    let unlisten: (() => void) | null = null;
    listen<{ percent: number; downloaded_bytes: number; total_bytes: number }>(
      'update-download-progress',
      (event) => {
        appUpdateDownloadPercent = event.payload.percent;
      }
    ).then((fn) => { unlisten = fn; });
    return () => { unlisten?.(); };
  });
</script>

<div class="flex flex-col h-screen" style="background: var(--bg);">
  <!-- Header -->
  <header class="flex items-center justify-between px-6 pt-5 pb-0 shrink-0">
    <nav class="tabs">
      <button class="tab" class:tab-active={activeTab === 0} onclick={() => (activeTab = 0)}>
        {t('menu.home')}
      </button>
      <button class="tab" class:tab-active={activeTab === 1} onclick={() => { activeTab = 1; settingsRefreshKey++; }}>
        {t('menu.settings')}
      </button>
      <button class="tab" class:tab-active={activeTab === 2} onclick={() => (activeTab = 2)}>
        <span class="inline-flex items-center gap-1.5">
          {t('menu.about')}
          {#if appUpdateInfo}
            <span
              class="inline-block w-2 h-2 rounded-full shrink-0"
              style="background: var(--danger);"
              aria-label={t('about.update_available', { version: appUpdateInfo.version })}
            ></span>
          {/if}
        </span>
      </button>
    </nav>
    <button
      class="btn btn-ghost p-2"
      onclick={onThemeToggle}
      title={t('settings.theme')}
      aria-label={t('settings.theme')}
    >
      {#if theme === 'dark'}
        <svg xmlns="http://www.w3.org/2000/svg" class="h-4 w-4" fill="none" viewBox="0 0 24 24" stroke="currentColor">
          <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M12 3v1m0 16v1m9-9h-1M4 12H3m15.364 6.364l-.707-.707M6.343 6.343l-.707-.707m12.728 0l-.707.707M6.343 17.657l-.707.707M16 12a4 4 0 11-8 0 4 4 0 018 0z" />
        </svg>
      {:else}
        <svg xmlns="http://www.w3.org/2000/svg" class="h-4 w-4" fill="none" viewBox="0 0 24 24" stroke="currentColor">
          <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M20.354 15.354A9 9 0 018.646 3.646 9.003 9.003 0 0012 21a9.003 9.003 0 008.354-5.646z" />
        </svg>
      {/if}
    </button>
  </header>

  <!-- Content -->
  <main class="flex-1 overflow-y-auto p-6">
    <div style="display: {activeTab === 0 ? 'contents' : 'none'}">
      <HomeTab {lang} runningStates={gRunningStates} blitzPaths={gBlitzPaths} {onPathsChange} {onRefreshRunning} />
    </div>
    <div style="display: {activeTab === 1 ? 'contents' : 'none'}">
      <SettingsTab {lang} {onLangChange} refreshKey={settingsRefreshKey} />
    </div>
    <div style="display: {activeTab === 2 ? 'contents' : 'none'}">
      <AboutTab
        {lang}
        {appVersion}
        updateInfo={appUpdateInfo}
        checkingUpdate={checkingAppUpdate}
        downloadingUpdate={downloadingAppUpdate}
        downloadPercent={appUpdateDownloadPercent}
        onCheckUpdate={() => checkAppUpdate(false)}
        onDoUpdate={startAppUpdate}
      />
    </div>
  </main>
</div>

{#if showUpdateModal && appUpdateInfo}
  <div
    class="modal-backdrop"
    style="z-index: 1000;"
    role="dialog"
    aria-modal="true"
    tabindex="-1"
    onclick={(e: MouseEvent) => { if (e.target === e.currentTarget) dismissUpdateModal(); }}
    onkeydown={(e: KeyboardEvent) => e.key === 'Escape' && dismissUpdateModal()}
  >
    <div class="modal-box">
      <h3 class="text-lg font-bold mb-2">{t('about.update_dialog_title')}</h3>
      <p class="text-sm mb-3">
        {t('about.update_dialog_msg', { current: appVersion, version: appUpdateInfo.version })}
      </p>
      {#if updateModalError}
        <p class="text-xs mb-3" style="color: var(--danger);">{updateModalError}</p>
      {/if}
      {#if downloadingAppUpdate}
        <div class="flex flex-col gap-2 py-2">
          <progress class="progress w-full" value={appUpdateDownloadPercent} max="100"></progress>
          <span class="text-xs text-muted text-center">
            {t('about.update_download_progress', { percent: String(appUpdateDownloadPercent) })}
          </span>
        </div>
      {:else}
        <div class="modal-action">
          <button class="btn btn-sm btn-outline" onclick={dismissUpdateModal}>{t('button.later')}</button>
          <button class="btn btn-sm btn-primary" onclick={() => { startAppUpdate().catch(() => {}); }}>
            {t('about.update_now')}
          </button>
        </div>
      {/if}
    </div>
  </div>
{/if}
