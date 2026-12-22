(() => {
  'use strict';

  const MAX_BATCH = 25;
  const MAX_FILE_BYTES = 25 * 1024 * 1024;
  const BATCH_CONCURRENCY = 2;
  const SHORTCUT_PROCESS_URL = 'https://ink.craigcabrey.com/api/process';

  const state = {
    items: [],
    nextId: 1,
    view: 'upload', // 'upload' | 'single' | 'batch'
    activeId: null,
    displayMode: 'after', // 'after' | 'before' | 'preview'
    queueRunning: false,
    cropDraft: null,
  };

  let batchShareCache = { key: null, supported: false };
  let copyStatusTimer = null;

  // DOM references
  const $ = (id) => document.getElementById(id);
  const dom = {
    globalNotice: $('global-notice'),
    fileInput: $('file-input'),
    viewUpload: $('view-upload'),
    dropZone: $('drop-zone'),
    btnChoose: $('btn-choose'),

    viewSingle: $('view-single'),
    btnBackBatch: $('btn-back-batch'),
    singleFilename: $('single-filename'),
    singleStage: $('single-stage'),
    singleImage: $('single-image'),
    singleLoading: $('single-loading'),
    singleLoadingText: $('single-loading-text'),
    singleError: $('single-error'),
    singleErrorText: $('single-error-text'),
    btnSingleRetry: $('btn-single-retry'),
    tabAfter: $('tab-after'),
    tabBefore: $('tab-before'),
    tabPreview: $('tab-preview'),
    previewNote: $('preview-note'),
    btnSave: $('btn-save'),
    saveHint: $('save-hint'),
    btnDownloadLink: $('btn-download-link'),
    btnAdjustCrop: $('btn-adjust-crop'),
    btnPrepAnother: $('btn-prep-another'),
    btnSingleAdd: $('btn-single-add'),

    viewBatch: $('view-batch'),
    batchTitle: $('batch-title'),
    batchSubtitle: $('batch-subtitle'),
    batchProgressFill: $('batch-progress-fill'),
    btnBatchAdd: $('btn-batch-add'),
    btnShareAll: $('btn-share-all'),
    btnDownloadZip: $('btn-download-zip'),
    btnStartOver: $('btn-start-over'),
    batchGrid: $('batch-grid'),

    btnShortcutGuide: $('btn-shortcut-guide'),
    shortcutModal: $('shortcut-modal'),
    btnShortcutClose: $('btn-shortcut-close'),
    btnShortcutDone: $('btn-shortcut-done'),
    btnCopyShortcutUrl: $('btn-copy-shortcut-url'),
    shortcutCopyStatus: $('shortcut-copy-status'),

    cropModal: $('crop-modal'),
    cropViewport: $('crop-viewport'),
    cropStage: $('crop-stage'),
    cropImage: $('crop-image'),
    cropBox: $('crop-box'),
    cropError: $('crop-error'),
    cropZoom: $('crop-zoom'),
    cropZoomValue: $('crop-zoom-value'),
    btnCropRotate: $('btn-crop-rotate'),
    btnCropReset: $('btn-crop-reset'),
    btnCropClose: $('btn-crop-close'),
    btnCropCancel: $('btn-crop-cancel'),
    btnCropApply: $('btn-crop-apply'),
  };

  function showNotice(message, isInfo = false) {
    if (!message) {
      dom.globalNotice.hidden = true;
      dom.globalNotice.textContent = '';
      dom.globalNotice.classList.remove('is-info');
      return;
    }
    dom.globalNotice.textContent = message;
    dom.globalNotice.classList.toggle('is-info', isInfo);
    dom.globalNotice.hidden = false;
  }

  function sanitizeStem(filename) {
    const base = String(filename || 'photo').split(/[\\/]/).pop() || 'photo';
    const dotIdx = base.lastIndexOf('.');
    const stem = dotIdx > 0 ? base.slice(0, dotIdx) : base;
    const cleaned = stem
      .replace(/[^A-Za-z0-9_-]+/g, '-')
      .replace(/-+/g, '-')
      .replace(/^-|-$/g, '')
      .slice(0, 64);
    return cleaned || 'photo';
  }

  function outputFilename(item) {
    return `${sanitizeStem(item.file.name)}-aura.jpg`;
  }

  function revokeItemUrl(item, key) {
    if (item[key]) {
      URL.revokeObjectURL(item[key]);
      item[key] = null;
    }
  }

  function revokeAllItemUrls(item) {
    revokeItemUrl(item, 'originalUrl');
    revokeItemUrl(item, 'originalFallbackUrl');
    revokeItemUrl(item, 'resultUrl');
    revokeItemUrl(item, 'previewUrl');
  }

  function originalDisplayUrl(item) {
    if (!item) return null;
    return item.originalFallbackUrl || (item.originalLoadFailed ? null : item.originalUrl);
  }

  function needsOriginalFallback(file) {
    if (!file) return false;
    const name = String(file.name || '');
    const type = String(file.type || '');
    return /\.(heic|heif|tiff?)$/i.test(name) || /^image\/(heic|heif|tiff)/i.test(type);
  }

  function resetAll() {
    closeCropModal();
    for (const item of state.items) {
      if (item.abortController) {
        item.abortController.abort();
      }
      if (item.previewAbortController) {
        item.previewAbortController.abort();
      }
      if (item.originalFallbackAbortController) {
        item.originalFallbackAbortController.abort();
      }
      revokeAllItemUrls(item);
    }
    state.items = [];
    state.activeId = null;
    state.displayMode = 'after';
    state.view = 'upload';
    dom.fileInput.value = '';
    showNotice('');
    render();
  }

  function getActiveItem() {
    return state.items.find((it) => it.id === state.activeId) || null;
  }

  function cropKey(item) {
    const c = item.crop
      ? `${item.crop.x.toFixed(5)},${item.crop.y.toFixed(5)},${item.crop.w.toFixed(5)},${item.crop.h.toFixed(5)}`
      : 'auto';
    return `${item.orientation}|${c}`;
  }

  function parseCropHeader(value) {
    if (!value) return null;
    const parts = value.split(',').map((s) => Number.parseFloat(s.trim()));
    if (parts.length !== 4 || parts.some((n) => !Number.isFinite(n))) {
      return null;
    }
    return { x: parts[0], y: parts[1], w: parts[2], h: parts[3] };
  }

  async function readErrorMessage(resp) {
    if (resp.status === 403) {
      return 'Your access session expired. Refresh this page to sign back in.';
    }
    if (resp.status === 503) {
      return 'InkPrep is temporarily unavailable right now. Please try again in a moment.';
    }
    if (resp.status === 413) {
      return 'This photo is larger than the 25 MB limit.';
    }
    try {
      const data = await resp.json();
      if (data && typeof data.error === 'string' && data.error.trim()) {
        return data.error;
      }
    } catch {
      // Ignore JSON parse failures.
    }
    if (resp.status === 415) {
      return "We couldn't read this image file. Try a JPEG, PNG, or WebP photo.";
    }
    return `Could not prepare this photo (HTTP ${resp.status}).`;
  }

  function buildFormData(item) {
    const fd = new FormData();
    fd.append('image', item.file, item.file.name || 'photo.jpg');
    fd.append('orientation', item.orientation || 'auto');
    if (item.crop) {
      fd.append(
        'crop',
        `${item.crop.x.toFixed(5)},${item.crop.y.toFixed(5)},${item.crop.w.toFixed(5)},${item.crop.h.toFixed(5)}`
      );
    }
    return fd;
  }

  function handleFilesSelected(fileList) {
    const incoming = Array.from(fileList || []).filter(
      (f) => f && (f.type.startsWith('image/') || /\.(jpe?g|png|webp|tiff?|bmp|heic|heif)$/i.test(f.name))
    );
    dom.fileInput.value = '';

    if (incoming.length === 0) {
      showNotice('Please choose one or more image files.');
      return;
    }

    const remaining = MAX_BATCH - state.items.length;
    if (remaining <= 0) {
      showNotice(`You can prep up to ${MAX_BATCH} photos at once. Start over to add a new batch.`);
      return;
    }

    let cappedNotice = '';
    const slice = incoming.slice(0, remaining);
    if (incoming.length > remaining) {
      cappedNotice = `Only the first ${remaining} photo${remaining === 1 ? '' : 's'} were added (limit is ${MAX_BATCH} per batch).`;
    }

    const newItems = slice.map((file) => {
      const tooLarge = file.size > MAX_FILE_BYTES;
      return {
        id: state.nextId++,
        file,
        originalUrl: URL.createObjectURL(file),
        originalFallbackBlob: null,
        originalFallbackUrl: null,
        originalFallbackLoading: false,
        originalFallbackError: null,
        originalFallbackAbortController: null,
        originalLoadFailed: false,
        resultBlob: null,
        resultUrl: null,
        previewBlob: null,
        previewUrl: null,
        previewKey: null,
        previewRequestKey: null,
        previewLoading: false,
        previewError: null,
        previewAbortController: null,
        orientation: 'auto',
        crop: null,
        appliedCrop: null,
        width: 1600,
        height: 1200,
        status: tooLarge ? 'error' : 'queued', // 'queued' | 'processing' | 'ready' | 'error'
        error: tooLarge ? 'This photo is larger than the 25 MB limit.' : null,
        abortController: null,
      };
    });

    state.items.push(...newItems);
    showNotice(cappedNotice, Boolean(cappedNotice));

    if (state.items.length === 1) {
      state.view = 'single';
      state.activeId = state.items[0].id;
      state.displayMode = 'after';
    } else if (state.view === 'upload' || state.view === 'single') {
      state.view = 'batch';
      if (!state.activeId) {
        state.activeId = state.items[0].id;
      }
    }

    render();
    kickQueue();
  }

  async function processItem(item) {
    if (item.abortController) {
      item.abortController.abort();
    }
    if (item.previewAbortController) {
      item.previewAbortController.abort();
      item.previewAbortController = null;
    }
    const controller = new AbortController();
    item.abortController = controller;
    item.status = 'processing';
    item.error = null;
    item.previewError = null;
    item.previewLoading = false;
    item.previewRequestKey = null;
    // Invalidate stale E-Ink preview when re-processing.
    revokeItemUrl(item, 'previewUrl');
    item.previewBlob = null;
    item.previewKey = null;

    render();

    try {
      const resp = await fetch('/api/process', {
        method: 'POST',
        body: buildFormData(item),
        signal: controller.signal,
      });
      if (!resp.ok) {
        const msg = await readErrorMessage(resp);
        throw new Error(msg);
      }
      const blob = await resp.blob();
      const width = Number.parseInt(resp.headers.get('X-InkPrep-Width') || '', 10) || 1600;
      const height = Number.parseInt(resp.headers.get('X-InkPrep-Height') || '', 10) || 1200;
      const headerCrop = parseCropHeader(resp.headers.get('X-InkPrep-Crop'));

      if (controller.signal.aborted) return;

      revokeItemUrl(item, 'resultUrl');
      item.resultBlob = blob;
      item.resultUrl = URL.createObjectURL(blob);
      item.width = width;
      item.height = height;
      item.appliedCrop = headerCrop || item.crop;
      item.status = 'ready';
      item.error = null;

      if (state.view === 'single' && state.activeId === item.id && state.displayMode === 'preview') {
        ensurePreviewLoaded(item);
      }
    } catch (err) {
      if (err && err.name === 'AbortError') return;
      item.status = 'error';
      item.error = (err && err.message) || 'Could not prepare this photo.';
    } finally {
      if (item.abortController === controller) {
        item.abortController = null;
      }
      render();
    }
  }

  async function ensurePreviewLoaded(item) {
    if (!item || item.status !== 'ready') return;
    const key = cropKey(item);
    if (item.previewUrl && item.previewKey === key) return;
    if (item.previewLoading && item.previewRequestKey === key) return;

    if (item.previewAbortController) {
      item.previewAbortController.abort();
    }
    const controller = new AbortController();
    item.previewAbortController = controller;
    item.previewRequestKey = key;
    item.previewLoading = true;
    item.previewError = null;
    render();

    try {
      const resp = await fetch('/api/preview', {
        method: 'POST',
        body: buildFormData(item),
        signal: controller.signal,
      });
      if (!resp.ok) {
        throw new Error(await readErrorMessage(resp));
      }
      const blob = await resp.blob();
      if (controller.signal.aborted || cropKey(item) !== key) {
        return; // Aborted, reset, or crop changed while preview was in flight.
      }
      revokeItemUrl(item, 'previewUrl');
      item.previewBlob = blob;
      item.previewUrl = URL.createObjectURL(blob);
      item.previewKey = key;
    } catch (err) {
      if (err && err.name === 'AbortError') return;
      if (controller.signal.aborted || cropKey(item) !== key) return;
      item.previewError = (err && err.message) || 'Could not load E-Ink preview.';
    } finally {
      if (item.previewAbortController === controller) {
        item.previewAbortController = null;
        item.previewRequestKey = null;
        item.previewLoading = false;
        render();
      }
    }
  }

  async function ensureOriginalFallbackLoaded(item, { silentStart = false } = {}) {
    if (!item || item.originalFallbackUrl || item.originalFallbackLoading || item.file.size > MAX_FILE_BYTES) {
      return;
    }

    const controller = new AbortController();
    item.originalFallbackAbortController = controller;
    item.originalFallbackLoading = true;
    item.originalFallbackError = null;
    if (!silentStart) {
      render();
    }

    try {
      const fd = new FormData();
      fd.append('image', item.file, item.file.name || 'photo.jpg');
      const resp = await fetch('/api/original', {
        method: 'POST',
        body: fd,
        signal: controller.signal,
      });
      if (!resp.ok) {
        throw new Error(await readErrorMessage(resp));
      }
      const blob = await resp.blob();
      if (controller.signal.aborted) {
        return;
      }
      revokeItemUrl(item, 'originalFallbackUrl');
      item.originalFallbackBlob = blob;
      item.originalFallbackUrl = URL.createObjectURL(blob);
      item.originalFallbackError = null;

      if (state.cropDraft && state.cropDraft.itemId === item.id && !state.cropDraft.loaded) {
        dom.cropImage.src = item.originalFallbackUrl;
      }
    } catch (err) {
      if (err && err.name === 'AbortError') return;
      if (controller.signal.aborted) return;
      item.originalFallbackError = (err && err.message) || "Couldn't load the original photo.";
      if (state.cropDraft && state.cropDraft.itemId === item.id && !state.cropDraft.loaded) {
        showCropStatus(item.originalFallbackError, false);
      }
    } finally {
      if (item.originalFallbackAbortController === controller) {
        item.originalFallbackAbortController = null;
        item.originalFallbackLoading = false;
        render();
      }
    }
  }

  async function kickQueue() {
    if (state.queueRunning) return;
    state.queueRunning = true;
    try {
      const worker = async () => {
        while (true) {
          const next = state.items.find((it) => it.status === 'queued');
          if (!next) break;
          await processItem(next);
        }
      };
      const workers = [];
      for (let i = 0; i < BATCH_CONCURRENCY; i++) {
        workers.push(worker());
      }
      await Promise.all(workers);
    } finally {
      state.queueRunning = false;
    }
  }

  function supportsFileShare(item) {
    if (!item || !item.resultBlob || typeof navigator.canShare !== 'function' || typeof File !== 'function') {
      return false;
    }
    try {
      const file = new File([item.resultBlob], outputFilename(item), { type: 'image/jpeg' });
      return navigator.canShare({ files: [file] });
    } catch {
      return false;
    }
  }

  function triggerBlobDownload(blob, filename) {
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    a.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 60_000);
  }

  async function savePhoto(item) {
    if (!item || !item.resultBlob) return;
    const filename = outputFilename(item);
    if (supportsFileShare(item)) {
      try {
        const file = new File([item.resultBlob], filename, { type: 'image/jpeg' });
        await navigator.share({ files: [file], title: filename });
        return;
      } catch (err) {
        if (err && err.name === 'AbortError') return; // User cancelled share sheet.
      }
    }
    triggerBlobDownload(item.resultBlob, filename);
  }

  // Zero-dependency store-only ZIP builder (CRC-32 + local headers + central directory + EOCD)
  const CRC32_TABLE = (() => {
    const table = new Uint32Array(256);
    for (let i = 0; i < 256; i++) {
      let c = i;
      for (let j = 0; j < 8; j++) {
        c = (c & 1) ? (0xEDB88320 ^ (c >>> 1)) : (c >>> 1);
      }
      table[i] = c >>> 0;
    }
    return table;
  })();

  function crc32(bytes) {
    let crc = 0xFFFFFFFF;
    for (let i = 0; i < bytes.length; i++) {
      crc = CRC32_TABLE[(crc ^ bytes[i]) & 0xFF] ^ (crc >>> 8);
    }
    return (crc ^ 0xFFFFFFFF) >>> 0;
  }

  function dosDateTime(date = new Date()) {
    const year = Math.max(1980, date.getFullYear());
    const dosDate = ((year - 1980) << 9) | ((date.getMonth() + 1) << 5) | date.getDate();
    const dosTime = (date.getHours() << 11) | (date.getMinutes() << 5) | Math.floor(date.getSeconds() / 2);
    return { dosDate, dosTime };
  }

  async function buildStoreZip(entries) {
    const encoder = new TextEncoder();
    const { dosDate, dosTime } = dosDateTime();
    const buffers = await Promise.all(entries.map((entry) => entry.blob.arrayBuffer()));
    const parts = [];
    const centralDir = [];
    let offset = 0;

    for (let i = 0; i < entries.length; i++) {
      const entry = entries[i];
      const nameBytes = encoder.encode(entry.name);
      const data = new Uint8Array(buffers[i]);
      const checksum = crc32(data);

      const local = new Uint8Array(30 + nameBytes.length);
      const lv = new DataView(local.buffer);
      lv.setUint32(0, 0x04034B50, true); // Local file header signature
      lv.setUint16(4, 20, true);         // Version needed (2.0)
      lv.setUint16(6, 0x0800, true);     // UTF-8 flag
      lv.setUint16(8, 0, true);          // Method: STORE
      lv.setUint16(10, dosTime, true);
      lv.setUint16(12, dosDate, true);
      lv.setUint32(14, checksum, true);
      lv.setUint32(18, data.length, true);
      lv.setUint32(22, data.length, true);
      lv.setUint16(26, nameBytes.length, true);
      lv.setUint16(28, 0, true);         // Extra length
      local.set(nameBytes, 30);

      parts.push(local, data);

      const cd = new Uint8Array(46 + nameBytes.length);
      const cv = new DataView(cd.buffer);
      cv.setUint32(0, 0x02014B50, true); // Central directory signature
      cv.setUint16(4, 20, true);         // Version made by
      cv.setUint16(6, 20, true);         // Version needed
      cv.setUint16(8, 0x0800, true);     // UTF-8 flag
      cv.setUint16(10, 0, true);         // Method: STORE
      cv.setUint16(12, dosTime, true);
      cv.setUint16(14, dosDate, true);
      cv.setUint32(16, checksum, true);
      cv.setUint32(20, data.length, true);
      cv.setUint32(24, data.length, true);
      cv.setUint16(28, nameBytes.length, true);
      cv.setUint16(30, 0, true);         // Extra length
      cv.setUint16(32, 0, true);         // Comment length
      cv.setUint16(34, 0, true);         // Disk number
      cv.setUint16(36, 0, true);         // Internal attrs
      cv.setUint32(38, 0, true);         // External attrs
      cv.setUint32(42, offset, true);    // Local header offset
      cd.set(nameBytes, 46);
      centralDir.push(cd);

      offset += local.length + data.length;
    }

    let cdSize = 0;
    for (const cd of centralDir) {
      parts.push(cd);
      cdSize += cd.length;
    }

    const eocd = new Uint8Array(22);
    const ev = new DataView(eocd.buffer);
    ev.setUint32(0, 0x06054B50, true);
    ev.setUint16(4, 0, true);
    ev.setUint16(6, 0, true);
    ev.setUint16(8, entries.length, true);
    ev.setUint16(10, entries.length, true);
    ev.setUint32(12, cdSize, true);
    ev.setUint32(16, offset, true);
    ev.setUint16(20, 0, true);
    parts.push(eocd);

    return new Blob(parts, { type: 'application/zip' });
  }

  function uniqueOutputEntries(readyItems) {
    const used = new Set();
    return readyItems.map((it) => {
      const stem = sanitizeStem(it.file.name);
      let candidate = `${stem}-aura.jpg`;
      let suffix = 2;
      while (used.has(candidate)) {
        candidate = `${stem}-${suffix}-aura.jpg`;
        suffix += 1;
      }
      used.add(candidate);
      return { item: it, name: candidate, blob: it.resultBlob };
    });
  }

  function buildReadyFiles() {
    const ready = state.items.filter((it) => it.status === 'ready' && it.resultBlob);
    return uniqueOutputEntries(ready).map((entry) => ({
      item: entry.item,
      name: entry.name,
      file: new File([entry.blob], entry.name, { type: 'image/jpeg' }),
    }));
  }

  function canShareBatch(entries) {
    if (
      !Array.isArray(entries) ||
      entries.length === 0 ||
      typeof navigator.canShare !== 'function' ||
      typeof File !== 'function'
    ) {
      return false;
    }
    try {
      const files = entries.map((entry) => (
        entry.file && entry.file instanceof File
          ? entry.file
          : new File([entry.blob], entry.name, { type: 'image/jpeg' })
      ));
      return Boolean(navigator.canShare({ files }));
    } catch {
      return false;
    }
  }

  async function shareAllPhotos() {
    const entries = buildReadyFiles();
    if (entries.length === 0) return;
    if (typeof navigator.share !== 'function') {
      showNotice('Could not open the share sheet for all photos. Try Download All (.zip) instead.');
      return;
    }
    const files = entries.map((entry) => entry.file);
    try {
      await navigator.share({ files, title: 'Aura Ink Photos' });
    } catch (err) {
      if (err && err.name === 'AbortError') return; // User cancelled share sheet.
      showNotice('Could not open the share sheet for all photos. Try Download All (.zip) instead.');
    }
  }

  async function downloadAllZip() {
    const ready = state.items.filter((it) => it.status === 'ready' && it.resultBlob);
    if (ready.length === 0) return;

    dom.btnDownloadZip.disabled = true;
    dom.btnDownloadZip.textContent = 'Building zip…';

    try {
      const entries = uniqueOutputEntries(ready);
      const zipBlob = await buildStoreZip(entries);
      triggerBlobDownload(zipBlob, 'inkprep-aura-photos.zip');
    } catch {
      showNotice('Could not create the zip file. You can still download photos individually.');
    } finally {
      renderBatch();
    }
  }

  // Rendering
  function render() {
    dom.viewUpload.hidden = state.view !== 'upload';
    dom.viewSingle.hidden = state.view !== 'single';
    dom.viewBatch.hidden = state.view !== 'batch';

    if (state.view === 'single') {
      renderSingle();
    } else if (state.view === 'batch') {
      renderBatch();
    }
  }

  function renderSingle() {
    const item = getActiveItem();
    if (!item) {
      state.view = state.items.length > 0 ? 'batch' : 'upload';
      render();
      return;
    }

    dom.btnBackBatch.hidden = state.items.length <= 1;
    dom.singleFilename.textContent = item.file.name;

    const isPortrait = item.height > item.width;
    dom.singleStage.classList.toggle('portrait', isPortrait);
    dom.singleStage.classList.toggle('landscape', !isPortrait);

    // Toggle pills
    for (const [mode, btn] of [
      ['after', dom.tabAfter],
      ['before', dom.tabBefore],
      ['preview', dom.tabPreview],
    ]) {
      const active = state.displayMode === mode;
      btn.classList.toggle('is-active', active);
      btn.setAttribute('aria-selected', String(active));
    }
    dom.previewNote.hidden = state.displayMode !== 'preview';

    // Stage content
    dom.singleImage.classList.toggle('is-before', state.displayMode === 'before');
    dom.singleLoading.hidden = true;
    dom.singleError.hidden = true;

    if (state.displayMode === 'before') {
      if (
        (needsOriginalFallback(item.file) || item.originalLoadFailed) &&
        !item.originalFallbackUrl &&
        !item.originalFallbackError &&
        !item.originalFallbackLoading &&
        item.file.size <= MAX_FILE_BYTES
      ) {
        ensureOriginalFallbackLoaded(item, { silentStart: true });
      }
      const displayUrl = originalDisplayUrl(item);
      if (item.originalFallbackLoading) {
        dom.singleImage.hidden = true;
        dom.singleLoadingText.textContent = 'Loading original photo…';
        dom.singleLoading.hidden = false;
      } else if (item.originalFallbackError) {
        dom.singleImage.hidden = true;
        dom.singleErrorText.textContent = item.originalFallbackError;
        dom.singleError.hidden = false;
      } else if (displayUrl) {
        if (dom.singleImage.src !== displayUrl) {
          dom.singleImage.src = displayUrl;
        }
        dom.singleImage.hidden = false;
      } else {
        dom.singleImage.hidden = true;
        dom.singleErrorText.textContent = item.file.size > MAX_FILE_BYTES
          ? 'This photo is larger than the 25 MB limit.'
          : "Couldn't load the original photo.";
        dom.singleError.hidden = false;
      }
    } else if (item.status === 'queued' || item.status === 'processing') {
      if (item.resultUrl) {
        dom.singleImage.src = item.resultUrl;
        dom.singleImage.hidden = false;
      } else {
        dom.singleImage.hidden = true;
      }
      dom.singleLoadingText.textContent = 'Prepping for Aura Ink…';
      dom.singleLoading.hidden = false;
    } else if (item.status === 'error') {
      dom.singleImage.hidden = true;
      dom.singleErrorText.textContent = item.error || 'Could not prepare this photo.';
      dom.singleError.hidden = false;
    } else if (state.displayMode === 'preview') {
      if (item.previewLoading) {
        if (item.resultUrl) {
          dom.singleImage.src = item.resultUrl;
          dom.singleImage.hidden = false;
        }
        dom.singleLoadingText.textContent = 'Rendering E-Ink preview…';
        dom.singleLoading.hidden = false;
      } else if (item.previewError) {
        dom.singleImage.hidden = true;
        dom.singleErrorText.textContent = item.previewError;
        dom.singleError.hidden = false;
      } else if (item.previewUrl && item.previewKey === cropKey(item)) {
        dom.singleImage.src = item.previewUrl;
        dom.singleImage.hidden = false;
      } else {
        dom.singleImage.src = item.resultUrl;
        dom.singleImage.hidden = false;
      }
    } else {
      dom.singleImage.src = item.resultUrl;
      dom.singleImage.hidden = false;
    }

    // Actions
    const canSave = item.status === 'ready' && Boolean(item.resultBlob);
    dom.btnSave.disabled = !canSave;
    const shareAvailable = canSave && supportsFileShare(item);
    dom.btnSave.textContent = shareAvailable ? 'Send / Save Photo' : 'Download Photo';
    dom.saveHint.hidden = !shareAvailable;
    dom.btnDownloadLink.hidden = !shareAvailable;
    dom.btnAdjustCrop.disabled = item.status === 'processing' || item.file.size > MAX_FILE_BYTES;
  }

  function renderBatch() {
    const total = state.items.length;
    const readyItems = state.items.filter((it) => it.status === 'ready' && it.resultBlob);
    const readyCount = readyItems.length;
    const errorCount = state.items.filter((it) => it.status === 'error').length;
    const doneCount = readyCount + errorCount;

    if (doneCount < total) {
      dom.batchTitle.textContent = `Prepping ${Math.min(doneCount + 1, total)} of ${total}…`;
      dom.batchSubtitle.textContent = `${readyCount} ready so far`;
    } else if (errorCount > 0) {
      dom.batchTitle.textContent = `${readyCount} of ${total} ready`;
      dom.batchSubtitle.textContent = `${errorCount} photo${errorCount === 1 ? '' : 's'} need attention`;
    } else {
      dom.batchTitle.textContent = `${total} photo${total === 1 ? '' : 's'} ready`;
      dom.batchSubtitle.textContent = 'Crisp full-tone JPEGs sized for Aura Ink';
    }

    const pct = total > 0 ? Math.round((doneCount / total) * 100) : 0;
    dom.batchProgressFill.style.width = `${pct}%`;

    const shareKey = readyItems.map((it) => `${it.id}:${it.resultUrl || ''}`).join('|');
    if (readyCount === 0) {
      batchShareCache = { key: '', supported: false };
    } else if (shareKey !== batchShareCache.key) {
      batchShareCache = {
        key: shareKey,
        supported: canShareBatch(uniqueOutputEntries(readyItems)),
      };
    }
    const showShareAll = readyCount > 0 && batchShareCache.supported;

    dom.btnShareAll.hidden = !showShareAll;
    dom.btnShareAll.disabled = !showShareAll;
    dom.btnShareAll.textContent = readyCount > 0
      ? `Share All (${readyCount}) to Aura`
      : 'Share All to Aura';

    dom.btnDownloadZip.disabled = readyCount === 0;
    dom.btnDownloadZip.textContent = readyCount > 0
      ? `Download All (${readyCount}) .zip`
      : 'Download All (.zip)';
    dom.btnDownloadZip.classList.toggle('btn-primary', !showShareAll);
    dom.btnDownloadZip.classList.toggle('btn-secondary', showShareAll);

    const frag = document.createDocumentFragment();
    for (const item of state.items) {
      const card = document.createElement('article');
      card.className = 'photo-card';

      const thumbBtn = document.createElement('button');
      thumbBtn.type = 'button';
      thumbBtn.className = 'photo-thumb-btn';
      thumbBtn.setAttribute('aria-label', `Inspect ${item.file.name}`);
      thumbBtn.addEventListener('click', () => {
        state.activeId = item.id;
        state.displayMode = 'after';
        state.view = 'single';
        render();
      });

      const img = document.createElement('img');
      img.className = 'photo-thumb-img';
      img.alt = item.file.name;
      const thumbUrl = item.resultUrl || originalDisplayUrl(item);
      if (thumbUrl) {
        img.src = thumbUrl;
      } else {
        img.hidden = true;
      }
      img.onerror = () => {
        if (item.resultUrl || img.dataset.fallbackTried) return;
        img.dataset.fallbackTried = '1';
        if (!item.originalFallbackUrl && !item.originalLoadFailed) {
          item.originalLoadFailed = true;
          ensureOriginalFallbackLoaded(item);
        }
      };
      thumbBtn.appendChild(img);

      if (item.status === 'processing' || item.status === 'queued') {
        const spinWrap = document.createElement('div');
        spinWrap.className = 'photo-thumb-spinner';
        const spin = document.createElement('div');
        spin.className = 'spinner';
        spinWrap.appendChild(spin);
        thumbBtn.appendChild(spinWrap);
      }

      const body = document.createElement('div');
      body.className = 'photo-card-body';

      const name = document.createElement('p');
      name.className = 'photo-card-name';
      name.textContent = item.file.name;
      body.appendChild(name);

      const status = document.createElement('p');
      status.className = 'photo-card-status';
      if (item.status === 'queued') {
        status.textContent = 'Waiting…';
      } else if (item.status === 'processing') {
        status.textContent = 'Prepping…';
      } else if (item.status === 'ready') {
        status.textContent = `Ready · ${item.width}×${item.height}`;
        status.classList.add('is-ready');
      } else {
        status.textContent = item.error || 'Error';
        status.classList.add('is-error');
      }
      body.appendChild(status);

      const actions = document.createElement('div');
      actions.className = 'photo-card-actions';

      if (item.status === 'ready') {
        const dlBtn = document.createElement('button');
        dlBtn.type = 'button';
        dlBtn.className = 'btn btn-secondary';
        dlBtn.textContent = 'Download';
        dlBtn.addEventListener('click', (e) => {
          e.stopPropagation();
          triggerBlobDownload(item.resultBlob, outputFilename(item));
        });
        actions.appendChild(dlBtn);
      } else if (item.status === 'error' && item.file.size <= MAX_FILE_BYTES) {
        const retryBtn = document.createElement('button');
        retryBtn.type = 'button';
        retryBtn.className = 'btn btn-secondary';
        retryBtn.textContent = 'Retry';
        retryBtn.addEventListener('click', (e) => {
          e.stopPropagation();
          item.status = 'queued';
          item.error = null;
          render();
          kickQueue();
        });
        actions.appendChild(retryBtn);
      }

      if (actions.childNodes.length > 0) {
        body.appendChild(actions);
      }

      card.append(thumbBtn, body);
      frag.appendChild(card);
    }

    dom.batchGrid.replaceChildren(frag);
  }

  // Adjust Crop Modal
  function maxCropSize(natW, natH, orientation) {
    const tar = orientation === 'portrait' ? 3 / 4 : 4 / 3;
    if (natW / natH >= tar) {
      return { maxW: (natH * tar) / natW, maxH: 1 };
    }
    return { maxW: 1, maxH: (natW / tar) / natH };
  }

  function currentDraftRect(draft) {
    const { maxW, maxH } = maxCropSize(draft.natW, draft.natH, draft.orientation);
    const w = maxW / draft.zoom;
    const h = maxH / draft.zoom;
    const cx = Math.min(1 - w / 2, Math.max(w / 2, draft.cx));
    const cy = Math.min(1 - h / 2, Math.max(h / 2, draft.cy));
    draft.cx = cx;
    draft.cy = cy;
    return { x: cx - w / 2, y: cy - h / 2, w, h };
  }

  function layoutCropStage() {
    const draft = state.cropDraft;
    if (!draft || !draft.loaded) return;

    const vpRect = dom.cropViewport.getBoundingClientRect();
    const availW = Math.max(120, vpRect.width - 32);
    const availH = Math.max(120, vpRect.height - 32);
    const imgAspect = draft.natW / draft.natH;

    let stageW;
    let stageH;
    if (availW / availH > imgAspect) {
      stageH = availH;
      stageW = stageH * imgAspect;
    } else {
      stageW = availW;
      stageH = stageW / imgAspect;
    }

    dom.cropStage.style.width = `${stageW}px`;
    dom.cropStage.style.height = `${stageH}px`;
    updateCropBox();
  }

  function updateCropBox() {
    const draft = state.cropDraft;
    if (!draft || !draft.loaded) return;
    const rect = currentDraftRect(draft);
    dom.cropBox.style.left = `${rect.x * 100}%`;
    dom.cropBox.style.top = `${rect.y * 100}%`;
    dom.cropBox.style.width = `${rect.w * 100}%`;
    dom.cropBox.style.height = `${rect.h * 100}%`;
    dom.cropZoom.value = draft.zoom.toFixed(2);
    dom.cropZoomValue.textContent = `${draft.zoom.toFixed(1)}×`;
    dom.btnCropRotate.textContent = draft.orientation === 'portrait'
      ? 'Switch to 4:3 landscape'
      : 'Switch to 3:4 portrait';
  }

  function showCropStatus(message, isStatus = false) {
    if (!message) {
      dom.cropError.hidden = true;
      dom.cropError.textContent = '';
      dom.cropError.classList.remove('is-status');
      return;
    }
    dom.cropError.textContent = message;
    dom.cropError.classList.toggle('is-status', isStatus);
    dom.cropError.hidden = false;
  }

  function openCropModal() {
    const item = getActiveItem();
    if (!item) return;

    const initialOrientation = item.orientation === 'auto'
      ? (item.height > item.width ? 'portrait' : 'landscape')
      : item.orientation;

    state.cropDraft = {
      itemId: item.id,
      natW: 0,
      natH: 0,
      loaded: false,
      orientation: initialOrientation,
      zoom: 1,
      cx: 0.5,
      cy: 0.5,
      dragging: null,
    };

    dom.btnCropApply.disabled = true;
    dom.btnCropRotate.disabled = true;
    dom.cropBox.hidden = true;
    showCropStatus('');

    dom.cropImage.onload = () => {
      if (!state.cropDraft || state.cropDraft.itemId !== item.id) return;
      const natW = dom.cropImage.naturalWidth;
      const natH = dom.cropImage.naturalHeight;
      if (!natW || !natH) {
        dom.cropImage.onerror();
        return;
      }
      state.cropDraft.natW = natW;
      state.cropDraft.natH = natH;
      state.cropDraft.loaded = true;
      dom.cropBox.hidden = false;
      showCropStatus('');
      dom.btnCropApply.disabled = false;
      dom.btnCropRotate.disabled = false;

      const base = item.crop || item.appliedCrop;
      if (base && base.w > 0 && base.h > 0) {
        const { maxW, maxH } = maxCropSize(natW, natH, state.cropDraft.orientation);
        const z = Math.min(2.5, Math.max(1, Math.min(maxW / base.w, maxH / base.h)));
        state.cropDraft.zoom = z;
        state.cropDraft.cx = base.x + base.w / 2;
        state.cropDraft.cy = base.y + base.h / 2;
      }

      layoutCropStage();
    };

    dom.cropImage.onerror = () => {
      if (!state.cropDraft || state.cropDraft.itemId !== item.id) return;
      state.cropDraft.loaded = false;
      dom.cropBox.hidden = true;
      dom.btnCropApply.disabled = true;
      dom.btnCropRotate.disabled = true;
      if (!item.originalFallbackUrl && !item.originalLoadFailed && item.file.size <= MAX_FILE_BYTES) {
        item.originalLoadFailed = true;
        showCropStatus('Loading original photo for cropping…', true);
        ensureOriginalFallbackLoaded(item);
        return;
      }
      showCropStatus("Couldn't load the original image for cropping. Try closing this dialog or using a JPEG/PNG photo.", false);
    };

    dom.cropModal.hidden = false;
    const needsFallback = needsOriginalFallback(item.file) || item.originalLoadFailed;
    if (item.originalFallbackUrl) {
      dom.cropImage.src = item.originalFallbackUrl;
    } else if (needsFallback) {
      if (item.originalFallbackError) {
        showCropStatus(item.originalFallbackError, false);
      } else if (item.file.size > MAX_FILE_BYTES) {
        showCropStatus('This photo is larger than the 25 MB limit.', false);
      } else {
        showCropStatus('Loading original photo for cropping…', true);
        ensureOriginalFallbackLoaded(item);
      }
    } else {
      dom.cropImage.src = item.originalUrl;
    }
  }

  function closeCropModal() {
    state.cropDraft = null;
    dom.cropModal.hidden = true;
    dom.cropImage.onload = null;
    dom.cropImage.onerror = null;
    dom.cropImage.removeAttribute('src');
    showCropStatus('');
    dom.cropBox.hidden = false;
    dom.btnCropApply.disabled = true;
    dom.btnCropRotate.disabled = true;
  }

  // Dragging crop box with Pointer Events
  dom.cropBox.addEventListener('pointerdown', (e) => {
    const draft = state.cropDraft;
    if (!draft || !draft.loaded) return;
    e.preventDefault();
    dom.cropBox.setPointerCapture(e.pointerId);
    const stageRect = dom.cropStage.getBoundingClientRect();
    draft.dragging = {
      pointerId: e.pointerId,
      startX: e.clientX,
      startY: e.clientY,
      startCx: draft.cx,
      startCy: draft.cy,
      stageW: Math.max(1, stageRect.width),
      stageH: Math.max(1, stageRect.height),
    };
  });

  dom.cropBox.addEventListener('pointermove', (e) => {
    const draft = state.cropDraft;
    if (!draft || !draft.dragging || draft.dragging.pointerId !== e.pointerId) return;
    const dx = (e.clientX - draft.dragging.startX) / draft.dragging.stageW;
    const dy = (e.clientY - draft.dragging.startY) / draft.dragging.stageH;
    draft.cx = draft.dragging.startCx + dx;
    draft.cy = draft.dragging.startCy + dy;
    updateCropBox();
  });

  function endCropDrag(e) {
    const draft = state.cropDraft;
    if (!draft || !draft.dragging || draft.dragging.pointerId !== e.pointerId) return;
    draft.dragging = null;
  }

  dom.cropBox.addEventListener('pointerup', endCropDrag);
  dom.cropBox.addEventListener('pointercancel', endCropDrag);

  dom.cropZoom.addEventListener('input', () => {
    if (!state.cropDraft || !state.cropDraft.loaded) return;
    state.cropDraft.zoom = Math.min(2.5, Math.max(1, Number.parseFloat(dom.cropZoom.value) || 1));
    updateCropBox();
  });

  dom.btnCropRotate.addEventListener('click', () => {
    if (!state.cropDraft || !state.cropDraft.loaded) return;
    state.cropDraft.orientation = state.cropDraft.orientation === 'portrait' ? 'landscape' : 'portrait';
    updateCropBox();
  });

  dom.btnCropReset.addEventListener('click', () => {
    const item = getActiveItem();
    closeCropModal();
    if (!item) return;
    item.orientation = 'auto';
    item.crop = null;
    processItem(item);
  });

  dom.btnCropApply.addEventListener('click', () => {
    const draft = state.cropDraft;
    const item = getActiveItem();
    if (!item) {
      closeCropModal();
      return;
    }
    if (!draft || !draft.loaded) {
      return;
    }
    const rect = currentDraftRect(draft);
    item.orientation = draft.orientation;
    item.crop = { x: rect.x, y: rect.y, w: rect.w, h: rect.h };
    closeCropModal();
    processItem(item);
  });

  dom.btnCropClose.addEventListener('click', closeCropModal);
  dom.btnCropCancel.addEventListener('click', closeCropModal);
  dom.cropModal.addEventListener('click', (e) => {
    if (e.target === dom.cropModal) {
      closeCropModal();
    }
  });
  // Shortcut Guide Modal
  function setShortcutCopyStatus(message, isError = false) {
    if (copyStatusTimer) {
      window.clearTimeout(copyStatusTimer);
      copyStatusTimer = null;
    }
    if (!message) {
      dom.shortcutCopyStatus.hidden = true;
      dom.shortcutCopyStatus.textContent = '';
      dom.shortcutCopyStatus.classList.remove('is-error');
      return;
    }
    dom.shortcutCopyStatus.textContent = message;
    dom.shortcutCopyStatus.classList.toggle('is-error', isError);
    dom.shortcutCopyStatus.hidden = false;
  }

  function openShortcutModal() {
    setShortcutCopyStatus('');
    dom.shortcutModal.hidden = false;
  }

  function closeShortcutModal() {
    setShortcutCopyStatus('');
    dom.shortcutModal.hidden = true;
  }

  async function copyShortcutUrl() {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
      try {
        await navigator.clipboard.writeText(SHORTCUT_PROCESS_URL);
        setShortcutCopyStatus('URL copied to clipboard.', false);
        copyStatusTimer = window.setTimeout(() => setShortcutCopyStatus(''), 3000);
        return;
      } catch {
        // Fall through to manual copy message.
      }
    }
    setShortcutCopyStatus('Could not copy automatically — select and copy the URL above.', true);
  }

  dom.btnShortcutGuide.addEventListener('click', openShortcutModal);
  dom.btnShortcutClose.addEventListener('click', closeShortcutModal);
  dom.btnShortcutDone.addEventListener('click', closeShortcutModal);
  dom.btnCopyShortcutUrl.addEventListener('click', copyShortcutUrl);
  dom.shortcutModal.addEventListener('click', (e) => {
    if (e.target === dom.shortcutModal) {
      closeShortcutModal();
    }
  });

  window.addEventListener('resize', () => {
    if (state.cropDraft && state.cropDraft.loaded) layoutCropStage();
  });
  window.addEventListener('keydown', (e) => {
    if (e.key !== 'Escape') return;
    if (state.cropDraft) {
      closeCropModal();
    } else if (!dom.shortcutModal.hidden) {
      closeShortcutModal();
    }
  });

  // Event bindings
  dom.btnChoose.addEventListener('click', () => dom.fileInput.click());
  dom.btnSingleAdd.addEventListener('click', () => dom.fileInput.click());
  dom.btnBatchAdd.addEventListener('click', () => dom.fileInput.click());
  dom.fileInput.addEventListener('change', (e) => handleFilesSelected(e.target.files));

  // Drag & drop on upload card
  ['dragenter', 'dragover'].forEach((evt) => {
    dom.dropZone.addEventListener(evt, (e) => {
      e.preventDefault();
      dom.dropZone.classList.add('is-dragover');
    });
  });
  ['dragleave', 'drop'].forEach((evt) => {
    dom.dropZone.addEventListener(evt, (e) => {
      e.preventDefault();
      dom.dropZone.classList.remove('is-dragover');
    });
  });
  dom.dropZone.addEventListener('drop', (e) => {
    if (e.dataTransfer && e.dataTransfer.files) {
      handleFilesSelected(e.dataTransfer.files);
    }
  });

  // Single view events
  dom.btnBackBatch.addEventListener('click', () => {
    state.view = 'batch';
    render();
  });

  for (const btn of [dom.tabAfter, dom.tabBefore, dom.tabPreview]) {
    btn.addEventListener('click', () => {
      const mode = btn.dataset.mode;
      state.displayMode = mode;
      renderSingle();
      if (mode === 'preview') {
        ensurePreviewLoaded(getActiveItem());
      }
    });
  }

  dom.btnSave.addEventListener('click', () => savePhoto(getActiveItem()));
  dom.btnDownloadLink.addEventListener('click', () => {
    const item = getActiveItem();
    if (item && item.resultBlob) {
      triggerBlobDownload(item.resultBlob, outputFilename(item));
    }
  });
  dom.singleImage.onerror = () => {
    if (state.view !== 'single' || state.displayMode !== 'before') return;
    const item = getActiveItem();
    if (!item) return;
    if (!item.originalFallbackUrl && !item.originalLoadFailed) {
      item.originalLoadFailed = true;
      ensureOriginalFallbackLoaded(item);
      return;
    }
    if (item.originalFallbackUrl && !item.originalFallbackError) {
      item.originalFallbackError = "Couldn't load the original photo.";
      renderSingle();
    }
  };

  dom.btnSingleRetry.addEventListener('click', () => {
    const item = getActiveItem();
    if (!item) return;
    if (state.displayMode === 'before') {
      item.originalFallbackError = null;
      revokeItemUrl(item, 'originalFallbackUrl');
      item.originalFallbackBlob = null;
      ensureOriginalFallbackLoaded(item);
    } else if (state.displayMode === 'preview' && item.status === 'ready') {
      item.previewError = null;
      ensurePreviewLoaded(item);
    } else {
      processItem(item);
    }
  });
  dom.btnAdjustCrop.addEventListener('click', openCropModal);
  dom.btnPrepAnother.addEventListener('click', resetAll);

  // Batch view events
  dom.btnShareAll.addEventListener('click', shareAllPhotos);
  dom.btnDownloadZip.addEventListener('click', downloadAllZip);
  dom.btnStartOver.addEventListener('click', resetAll);
})();
