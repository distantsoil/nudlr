const { core: { invoke }, event: { listen } } = window.__TAURI__;
const command = async (name, args) => {
  try { return await invoke(name, args); }
  catch (error) { throw new Error(typeof error === 'string' ? error : error?.message, { cause: error }); }
};
const api = {
  state: () => command('state'),
  engine: () => command('engine'),
  catalog: (brand, region) => command('catalog', { brand, region }),
  select: (index) => command('select', { index }),
  download: (fresh, resume) => command('download', { fresh, resume }),
  stop: () => command('stop'),
  drives: () => command('drives'),
  usbFingerprint: () => command('usb_fingerprint'),
  inspectDrive: (id) => command('inspect_drive', { id }),
  pickFolder: () => command('pick_folder'),
  export: (id, format) => command('export', { id: id ?? null, overwrite: false, format }),
  verifyUsb: (id) => command('verify_usb', { id }),
  eject: () => command('eject'),
  archiveConnect: (host, token) => command('archive_connect', { host, token }),
  archiveDisconnect: () => command('archive_disconnect'),
  archiveSearch: (filters, offset) => command('archive_search', { ...filters, offset }),
  archiveSave: (release) => command('archive_save', { package: release ?? null }),
  checkUpdate: () => command('check_update'),
  installUpdate: () => command('install_update'),
  link: (key) => command('link', { key }),
};
const $ = (id) => document.getElementById(id);
const nav = [...document.querySelectorAll('[data-nav]')];
let app, current, saved = false, busy = false, canStop = false, log = '', archive;
let update; // undefined until a check succeeds, null when up to date, otherwise the new version
let selectors = { brand: '', region: '', query: '' };
const formatSize = (bytes) => `${(Number(bytes) / 1e9).toLocaleString(undefined, { maximumFractionDigits: 1 })} GB`;
const formatTransfer = (bytes) => bytes < 1e9
  ? `${(bytes / 1e6).toLocaleString(undefined, { maximumFractionDigits: 1 })} MB`
  : formatSize(bytes);

function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (className) node.className = className;
  return node;
}

function button(label, action, secondary = false) {
  const node = element('button', label, secondary ? 'secondary' : undefined);
  node.type = 'button'; node.onclick = action;
  return node;
}

function group(className, ...nodes) {
  const result = element('div', undefined, className);
  result.append(...nodes);
  return result;
}
const actions = (...nodes) => group('actions', ...nodes);
const surface = (...nodes) => group('surface', ...nodes);

function details(entries) {
  const node = element('dl');
  for (const [key, value] of entries) node.append(element('dt', key), element('dd', value));
  return node;
}

function setError(text) { $('error').textContent = text; $('error').hidden = !text; }
function page(title, intro, section = 'home', step = -1) {
  $('title').textContent = title;
  $('intro').textContent = intro;
  $('steps').hidden = step < 0;
  [...$('steps').children].forEach((li, index) => { if (step === index) li.setAttribute('aria-current', 'step'); else li.removeAttribute('aria-current'); });
  nav.forEach((node) => { if (node.dataset.nav === section) node.setAttribute('aria-current', 'page'); else node.removeAttribute('aria-current'); });
  $('content').replaceChildren();
  setError('');
  $('title').focus();
  return $('content');
}

const progress = $('progress');
let progressSamples = [];
await listen('phase', ({ payload: { message, detail } }) => {
  if (!busy || $('stop').disabled) return;
  $('phase').textContent = message;
  $('detail').textContent = detail;
  progress.removeAttribute('value');
  progress.setAttribute('aria-label', message);
  progressSamples = [];
  $('activity').classList.remove('warning');
});

await listen('stock-retry', ({ payload: { attempt, delay, issue } }) => {
  if (!busy || $('stop').disabled) return;
  progressSamples = [];
  $('activity').classList.add('warning');
  $('phase').textContent = issue === 'offline' ? 'Connection lost' : 'Download connection interrupted';
  $('detail').textContent = `Retrying in ${delay} seconds (attempt ${attempt}). Any downloaded files will be reused.`;
  progress.removeAttribute('value');
  progress.setAttribute('aria-label', 'Waiting to retry');
});

await listen('staging-progress', ({ payload: { onDisk, prepared, total, inactive } }) => {
  if (!busy || $('stop').disabled || $('phase').textContent !== 'Downloading stock firmware') return;
  const ready = total > 0;
  const disk = onDisk > 0 ? `${formatTransfer(onDisk)} on disk, including temporary files.` : 'Waiting for the first files.';
  if (ready) {
    progress.value = Math.floor(100 * Math.min(prepared / total, 1));
    progress.setAttribute('aria-label', 'Firmware files prepared');
  } else {
    progress.removeAttribute('value');
  }
  const summary = ready ? `${formatTransfer(prepared)} of ${formatTransfer(total)} prepared (${progress.value}%). ${disk}` : disk;
  if (inactive) {
    progressSamples = [];
    $('detail').textContent = `${summary} Waiting for more file activity. The downloader is still running.`;
    return;
  }
  const now = performance.now();
  progressSamples = progressSamples.filter((sample) => now - sample.time <= 60_000 && sample.prepared <= prepared);
  const first = progressSamples[0];
  progressSamples.push({ time: now, prepared });
  const elapsed = first ? (now - first.time) / 1000 : 0;
  const advanced = first ? prepared - first.prepared : 0;
  const minutes = ready && elapsed >= 10 && advanced > 0 && total > prepared
    ? Math.ceil((total - prepared) * elapsed / advanced / 60) : 0;
  $('detail').textContent = minutes ? `${summary} About ${minutes} min left to prepare at the current pace.` : summary;
});
await listen('transfer-progress', ({ payload: { received, total } }) => {
  if (!busy || $('stop').disabled) return;
  progress.value = Math.floor(100 * received / total);
  $('detail').textContent = `${formatTransfer(received)} of ${formatTransfer(total)} received`;
});
await listen('update-installing', () => { canStop = false; $('stop').hidden = true; });
await listen('log', ({ payload }) => { log = payload; if ($('logContent')) $('logContent').textContent = log; });
await listen('close-blocked', () => setError(canStop ? 'Stop the active download before closing nudlr.' : 'Wait for the current operation before closing nudlr.'));
$('stop').onclick = async () => {
  $('stop').disabled = true;
  $('detail').textContent = 'Waiting for the downloader to stop…';
  try { await api.stop(); } catch (error) { setError(error.message); }
};

async function work(label, action, { stoppable = false, onError } = {}) {
  if (busy) return;
  busy = true; canStop = stoppable;
  $('content').inert = true; nav.forEach((node) => { node.disabled = true; });
  setError('');
  $('phase').textContent = label; $('detail').textContent = '';
  progressSamples = [];
  $('activity').classList.remove('warning');
  progress.removeAttribute('value');
  progress.setAttribute('aria-label', label);
  $('activity').hidden = false; $('stop').hidden = !stoppable; $('stop').disabled = false;
  try { return await action(); }
  catch (error) { if (onError?.(error) !== true) setError(error.message); }
  finally {
    busy = false; canStop = false;
    $('activity').hidden = true;
    $('content').inert = false; nav.forEach((node) => { node.disabled = false; });
  }
}

function home() {
  const body = page('Prepare a stock update USB', 'Match your Hyundai, Kia, or Genesis to a public firmware release. No account or terminal needed.');
  body.append(surface(element('h2', 'Public stock firmware'), element('p', 'nudlr downloads and verifies the stock release, then helps you prepare the USB.')),
    actions(button('Find my car', vehicle)));
  if (app?.job) {
    const job = app.job;
    body.append(surface(element('h2', job.ready ? 'Downloaded release' : 'Unfinished download'), details([['Vehicle', job.car.name], ['Release', job.car.selected]]),
      actions(button(job.ready ? 'Choose where to save it' : 'Resume this download', () => {
        current = job.car; saved = true;
        chooseDestination(job.ready);
      }, true))));
  }
}

const markets = new Intl.DisplayNames(undefined, { type: 'region' });
const marketName = (code) => code === 'EU' ? 'Europe (EU)' : code === 'ME' ? 'Middle East (ME)' : code === 'RU' ? 'Russia & CIS (RU)' : `${markets.of(code)} (${code})`;
function select(label, options, value) {
  const node = element('select');
  node.setAttribute('aria-label', label);
  for (const [id, name] of options) { const option = element('option', name); option.value = id; node.append(option); }
  node.value = value;
  return node;
}
function field(label, control) { const node = element('label', label); node.append(control); return node; }

function vehicle() {
  const body = page('Identify your car', 'Choose the brand and the market where the car was originally sold.', 'home', 0);
  const form = element('form');
  const brand = select('Brand', [['', 'Choose a brand'], ['hyundai', 'Hyundai'], ['kia', 'Kia'], ['genesis', 'Genesis']], selectors.brand);
  const region = select('Original market', [['', 'Choose a market'], ...app.regions.map((code) => [code, marketName(code)])], selectors.region);
  brand.required = region.required = true;
  const search = element('input'); search.type = 'search'; search.maxLength = 200; search.value = selectors.query; search.placeholder = 'e.g. EV6';
  const hint = element('p', 'Enter a model name or the start of the Software Version shown in your car’s system information.', 'field-hint');
  hint.id = 'vehicleSearchHint'; search.setAttribute('aria-describedby', hint.id);
  const submit = element('button', 'Find matching vehicles');
  form.append(group('fields', field('Brand', brand), field('Original market', region)), field('Model name or Software Version (optional)', search), hint, actions(submit, button('Back', home, true)));
  form.onsubmit = (event) => {
    event.preventDefault(); selectors = { brand: brand.value, region: region.value, query: search.value.trim() };
    work('Loading the public vehicle catalog', async () => showCatalog(await api.catalog(selectors.brand, selectors.region)), { stoppable: true })
      .then(() => $('catalogSearch')?.focus());
  };
  body.append(form);
}

function option(groupName, value, title, tags, ...details) {
  const label = element('label', undefined, 'option');
  const input = element('input'); input.type = 'radio'; input.name = groupName; input.value = value;
  const heading = element('span', undefined, 'option-heading');
  heading.append(element('strong', title), ...tags.map((tag) => element('small', tag, 'option-tag')));
  const words = element('span'); words.append(heading, ...details);
  label.append(input, words);
  return label;
}

function headUnitFamily(platform) {
  const code = platform.trim();
  switch (code.toUpperCase()) {
    case 'GEN5_WIDE': return 'Gen5W';
    case 'CCNC': return 'ccNC';
    default: return code;
  }
}

function showCatalog(cars) {
  const body = page('Confirm the exact vehicle', `Showing releases for ${marketName(selectors.region)}. Compare the model, head-unit family, and software version with your car.`, 'home', 0);
  const search = element('input'); search.id = 'catalogSearch'; search.type = 'search'; search.maxLength = 200; search.value = selectors.query;
  search.placeholder = 'Model name, model code, head unit, or software prefix';
  const matches = group('options'); matches.setAttribute('role', 'group'); matches.setAttribute('aria-label', 'Matching vehicles');
  const note = element('p', '', 'field-hint'); note.setAttribute('role', 'status');
  const clear = button('Show all vehicles', () => { search.value = ''; filter(); search.focus(); }, true);
  const check = element('input'); check.type = 'checkbox';
  const checkLabel = element('label', undefined, 'confirm'); checkLabel.replaceChildren(check, 'I checked the model, market, and software family.');
  const next = button('Confirm selected release', () => work('Confirming your selection', async () => {
    const selection = await api.select(Number(matches.querySelector(':checked').value));
    current = selection.car; saved = false;
    chooseDestination(selection.ready);
  }));
  const update = () => { next.disabled = !check.checked || !matches.querySelector(':checked'); };
  const visibleCars = cars.flatMap((car, index) => car.selected === car.versions[0]
    ? [{ car, index, family: headUnitFamily(car.platform) }] : []);
  function filter() {
    selectors.query = search.value.trim();
    const query = selectors.query.toLowerCase();
    const byName = [], byDetails = [];
    for (const entry of visibleCars) {
      const { car, family } = entry;
      if (car.name.toLowerCase().includes(query)) byName.push(entry);
      else if ([car.id, car.platform, family, ...car.versions].some((value) => value.toLowerCase().includes(query))) byDetails.push(entry);
    }
    const results = [...byName, ...byDetails];
    matches.replaceChildren(...results.map(({ car, index, family }) => {
      const media = car.media === 'USB' ? 'USB' : car.media === 'SD' ? 'SD card' : 'Media not confirmed';
      return option('car', index, car.name, [family || 'Head unit unknown', media],
        element('small', car.id), ...car.versions.map((version) => element('code', version, 'option-version')));
    }));
    matches.hidden = !results.length;
    clear.hidden = !query || results.length > 0;
    checkLabel.hidden = !results.length;
    note.textContent = results.length ? `${results.length} matching ${results.length === 1 ? 'release' : 'releases'}`
      : query ? 'No matches. Try a shorter model name or software prefix.' : 'No releases found. Check the brand and original market.';
    check.checked = false; update();
  }
  search.oninput = filter; matches.onchange = () => { check.checked = false; update(); }; check.onchange = update;
  body.append(field('Filter vehicles', search), note, clear, matches, checkLabel, actions(next, button('Change brand or market', vehicle, true)));
  filter();
}

function destinationPicker(verify, accept, reset = () => {}) {
  const list = group('options'); list.setAttribute('role', 'group'); list.setAttribute('aria-label', 'Detected USB drives');
  const summary = element('p', '', 'muted'); summary.setAttribute('aria-live', 'polite');
  const select = button(verify ? 'Verify selected USB' : 'Use selected USB', () => accept(list.querySelector(':checked').value));
  select.disabled = true; list.hidden = true;
  list.onchange = () => { reset(); select.disabled = !list.querySelector(':checked'); };
  const refresh = () => work('Looking for connected USB drives', async () => {
    reset();
    list.replaceChildren(); list.hidden = true; select.disabled = true;
    const devices = await api.drives();
    list.replaceChildren(...devices.map((d) => option('drive', d.id, d.label, [],
      element('small', `${d.root} · ${d.fs} · ${formatSize(d.available)} free`))));
    list.hidden = !devices.length;
    summary.textContent = devices.length ? 'Choose the drive by name and location.' : 'No mounted USB drive found. Drives appear here when you connect them.';
  });
  const node = group('', list, summary, actions(select, button('Refresh USB drives', refresh, true)));
  // Looks once, then again whenever a USB drive is plugged in or removed while this screen is open.
  const watch = async () => {
    const check = () => api.usbFingerprint().catch(() => known);
    let known;
    known = await check();
    await refresh();
    while (node.isConnected) {
      await new Promise((resolve) => setTimeout(resolve, 1500));
      const now = busy ? known : await check();
      if (now === known || busy || !node.isConnected) continue;
      known = now;
      await refresh();
    }
  };
  return { node, watch };
}

function chooseDestination(ready = false) {
  const body = page(ready ? 'Save the verified release' : 'Choose a destination', current.media === 'USB'
    ? 'Choose a USB drive or an empty folder on your computer for the verified files.'
    : 'This release is not listed for USB. Choose an empty folder on your computer.', 'home', ready ? 2 : 1);
  body.append(surface(details([['Vehicle', current.name], ['Release', current.selected], ['Market', current.region]])));
  if (current.media === 'USB') {
    const warning = group('notice warning drive-warning');
    warning.hidden = true;
    const picker = destinationPicker(false, (id) => work('Checking the selected USB drive', async () => {
      warning.hidden = true;
      const { drive, occupied, canFormat } = await api.inspectDrive(id);
      if (!occupied && drive.fs === 'exfat') {
        confirmDestination(ready, drive);
        return;
      }
      const format = button('Format as exFAT', () => {
        confirmDestination(ready, { ...drive, format: true });
      });
      format.className = 'danger';
      warning.replaceChildren(
        element('h2', occupied ? `Files found on ${drive.label}` : `${drive.label} needs exFAT`),
        element('p', canFormat
          ? 'Formatting erases all data on this USB volume. Back up anything you want to keep. nudlr will ask again before erasing it.'
          : 'Choose another USB, save to a folder, or prepare this USB with your operating system.'),
        actions(...(canFormat ? [format] : []), button('Leave drive alone', () => chooseDestination(ready), true)),
      );
      warning.hidden = false;
      warning.scrollIntoView({ block: 'nearest' });
    }), () => { warning.hidden = true; });
    body.append(picker.node, warning);
    requestAnimationFrame(() => { if (picker.node.isConnected) picker.watch(); });
  }
  body.append(actions(button(ready ? 'Save to a local folder' : 'Download to this computer', async () => {
    const root = await work('Choose an empty folder', api.pickFolder);
    if (!root) return;
    if (ready) copy({ root }); else confirmDestination(false, { root });
  }, current.media === 'USB'), button('Change vehicle', vehicle, true)));
}

function releaseDetails(destination) {
  const location = destination.id ? `${destination.label} · ${destination.root}` : destination.root;
  return surface(details([['Vehicle', current.name], ['Release', current.selected], ['Destination', location]]));
}

function confirmDestination(ready, destination) {
  const { format } = destination;
  const intro = ready
    ? format ? 'nudlr will ask before formatting the USB as exFAT.' : 'nudlr will check the USB again before writing the release.'
    : !destination.id ? 'nudlr downloads to temporary storage first, then copies the verified files to the folder below.'
    : format ? 'The USB stays untouched until the download is verified and you confirm formatting.' : 'The downloader lists file sizes at the start. Free space is checked again before the USB copy.';
  const body = page(ready ? 'Ready to write to the USB' : 'Ready to download', intro, 'home', ready ? 2 : 1);
  if (ready && format) body.append(element('p', 'Formatting erases all data on the selected USB volume.', 'notice warning'));
  body.append(releaseDetails(destination),
    actions(button(ready ? 'Begin' : saved ? 'Resume download' : 'Start download', () => ready ? copy(destination) : startDownload(destination)),
      button('Change destination', () => chooseDestination(ready), true)));
}

async function startDownload(destination, fresh = false) {
  page('Download in progress', 'Keep this window open while nudlr downloads and verifies the release.', 'home', 2)
    .append(releaseDetails(destination));
  const job = await work('Starting download', () => api.download(fresh, saved), { stoppable: true, onError: (error) => {
    const failure = error.cause;
    if (failure && Object.hasOwn(failure, 'job')) app.job = failure.job;
    downloadInterrupted(failure?.issue, destination);
    return true;
  } });
  if (!job) return;
  app.job = job;
  if (destination.id) confirmDestination(true, destination); else copy(destination);
}

function downloadInterrupted(issue, destination) {
  const offline = issue === 'offline' || (issue === 'connection' && !navigator.onLine);
  const reasons = {
    connection: 'The download service could not be reached after retrying. Check your connection and try again.',
    stopped: 'The download was stopped. You can pick up where it left off.',
    releaseChanged: 'The selected release is no longer an exact match in the public catalog. Choose a release again.',
    storage: 'There isn’t enough free space on this computer for the firmware. Free up space before trying again.',
    verification: 'The saved files could not be verified. Start a fresh download to continue.',
  };
  const reason = offline ? 'Your computer appears to be offline. Reconnect to the internet, then try again.'
    : reasons[issue] ?? 'The firmware download could not finish. You can retry or choose a release again.';
  const body = page('Download interrupted', '', 'home', 2);
  const warning = element('p', reason, 'notice warning');
  warning.setAttribute('role', 'status');
  const choices = [];
  if (issue !== 'releaseChanged') {
    const staged = app.job?.ready === false ? app.job.car : null;
    const canResume = issue !== 'verification' && staged
      && ['brand', 'region', 'id', 'selected', 'fingerprint'].every((key) => staged[key] === current[key]);
    const label = issue === 'verification' ? 'Start a fresh download' : canResume ? 'Resume download' : 'Try again';
    choices.push(button(label, () => startDownload(destination, issue === 'verification')));
  }
  choices.push(button('Choose another vehicle', vehicle, choices.length > 0));
  body.append(warning, releaseDetails(destination), actions(...choices));
}

function copy(destination) {
  if (!destination.id) {
    page('Saving stock files', 'Keep this window open while nudlr copies and checks the files.', 'home', 2)
      .append(releaseDetails(destination));
  }
  return work('Preparing to copy the verified release', async () => {
    const format = destination.format === true;
    const result = await api.export(destination.id, format);
    if (!result) {
      if (format) chooseDestination(true);
      return;
    }
    if (result.usb) verified(result.destination, result.brand);
    else page('Stock files saved', 'The copied files passed the size and CRC32 checks.', 'home', 3)
      .append(surface(details([['Folder', destination.root], ['Release', current.selected]])), actions(button('Finish', home)));
  }, { onError: () => {
    if (!destination.id) {
      page('Could not save stock files', 'The verified download is still available. Choose an empty folder to try again.', 'home', 2)
        .append(releaseDetails(destination), actions(button('Change destination', () => chooseDestination(true))));
    }
  } });
}

function verified(path, brand) {
  const section = brand ? 'home' : 'verify';
  page('USB copy verified', 'The files match the manifest’s sizes and CRC32 checksums. This does not verify OEM signatures or guarantee vehicle compatibility.', section, brand ? 3 : -1)
    .append(surface(details([['USB location', path]])), actions(button('Eject USB', () => work('Ejecting the verified USB', async () => {
      const label = await api.eject();
      page('Safe to remove', 'The operating system confirmed eject. Nothing has been installed to the car.', section, brand ? 3 : -1)
        .append(surface(details([['USB drive', label]])), actions(button('Finish', home), ...(brand ? [button('Manufacturer update instructions', () => openLink(brand), true)] : [])));
    }))));
}

function verify() {
  const body = page('Verify an existing USB', 'Check an existing stock update offline once the downloader is set up. The USB root must contain exactly one firmware manifest.', 'verify');
  const picker = destinationPicker(true, (id) => work('Checking files on the USB', async () => verified((await api.verifyUsb(id)).root)));
  body.append(picker.node); picker.watch();
}
const openLink = (key) => api.link(key).catch((error) => setError(error.message));

function archivePanel() {
  const panel = surface(element('h2', 'Private firmware archive'));
  if (!archive) {
    const setup = element('details');
    const form = element('form');
    const host = element('input');
    host.placeholder = 'archive.example.com'; host.required = true; host.maxLength = 300;
    host.spellcheck = false; host.autocapitalize = 'none';
    const token = element('input');
    token.type = 'password'; token.required = true; token.maxLength = 4096; token.autocomplete = 'off';
    form.append(field('Archive hostname', host), field('API token', token), actions(element('button', 'Connect')));
    form.onsubmit = (event) => {
      event.preventDefault();
      work('Connecting to your archive', async () => {
        const request = api.archiveConnect(host.value, token.value.trim());
        token.value = '';
        archive = await request;
        tools();
      }, { stoppable: true }).then(() => { if (!archive) token.focus(); });
    };
    setup.append(element('summary', 'Connect an archive account'), element('p', 'Use the hostname and API token from your archive provider. nudlr keeps the token only until you disconnect or close the app.'), form);
    panel.append(setup);
    return panel;
  }
  const form = element('form');
  const brand = select('Brand', [['', 'All brands'], ['hyundai', 'Hyundai'], ['kia', 'Kia'], ['genesis', 'Genesis']], '');
  const region = element('input'); region.placeholder = 'All markets'; region.maxLength = 2; region.pattern = '[A-Za-z]{2}'; region.autocapitalize = 'characters';
  const query = element('input'); query.type = 'search'; query.placeholder = 'Model name or software version'; query.maxLength = 200;
  const results = group('options');
  const status = element('p', '', 'muted'); status.setAttribute('role', 'status');
  const savedFile = element('p', '', 'muted'); savedFile.setAttribute('role', 'status');
  const save = (release) => work(release ? 'Downloading archive package' : 'Downloading optional archive client', async () => {
    savedFile.textContent = '';
    const path = await api.archiveSave(release);
    if (path) savedFile.textContent = release
      ? `Saved to ${path}. An archive is not a verified USB update.`
      : `Saved to ${path}. nudlr did not run the client.`;
  }, { stoppable: true });
  const search = (filters, offset) => work('Searching your archive', async () => {
    results.replaceChildren();
    status.textContent = '';
    const { packages, more } = await api.archiveSearch(filters, offset);
    const paging = actions();
    if (offset) paging.append(button('Previous page', () => search(filters, offset - 50), true));
    if (more) paging.append(button('Next page', () => search(filters, offset + 50), true));
    status.textContent = packages.length ? `${packages.length} stock package${packages.length === 1 ? '' : 's'} on this page.` : 'No stock packages on this page.';
    results.append(...packages.map((p) => {
      const download = button(p.complete ? 'Save package' : 'Package incomplete', () => save(p.id), true);
      download.disabled = !p.complete || !archive.canDownload;
      download.setAttribute('aria-label', `${download.textContent}: ${p.id}`);
      return surface(element('h3', p.name || p.model), details([
        ['Package ID', p.id], ['Release', p.version], ...(p.released ? [['Build date', p.released]] : []), ['Package files', formatSize(p.bytes)]
      ]), actions(download));
    }), paging);
  }, { stoppable: true });
  form.onsubmit = (event) => {
    event.preventDefault();
    search({ brand: brand.value, region: region.value.trim().toUpperCase(), query: query.value.trim() }, 0);
  };
  form.append(group('fields', field('Brand', brand), field('Original market code', region)), field('Find a release', query), actions(element('button', 'Search stock releases')));
  panel.append(
    element('p', `Connected to ${archive.origin}. ${archive.canDownload ? 'Archive files are saved to your computer, not prepared as a USB update.' : 'This token can search but does not have firmware download permission.'}`),
    actions(button('Save optional CLI client', () => save(), true), button('Disconnect archive', () => work('Disconnecting archive', async () => {
      await api.archiveDisconnect();
      archive = undefined;
      tools();
    }), true)),
    savedFile, form, status, results
  );
  return panel;
}

function tools() {
  const body = page('Source & tools', 'Guided update uses the public source. It never switches to the private archive.', 'tools');
  body.append(surface(element('h2', 'Public stock firmware · nudl'), element('p', 'Andrew Gunnerson’s nudl downloads publicly available firmware from Hyundai Motor Group. No account is needed.'),
    actions(button('Check downloader', () => work('Checking the downloader', async () => {
      const version = await api.engine(); $('toolVersion').textContent = `nudl ${version} is ready.`;
    })), button('View nudl release on GitHub', () => openLink('release'), true)), Object.assign(element('p', '', 'muted'), { id: 'toolVersion' })),
    archivePanel());
}

function logs() {
  page('Downloader logs', 'Technical details from this session. Logs stay in this window.', 'logs')
    .append(Object.assign(element('pre', log || 'No downloader messages yet.', 'surface'), { id: 'logContent' }));
}

function showUpdate() {
  $('aboutNav').textContent = update ? 'About · Update' : 'About';
  if (!$('updateStatus')) return;
  $('updateStatus').textContent = update ? `nudlr ${update} is available. You have ${app.version}.`
    : update === null ? `You have the latest version, ${app.version}.` : `You have version ${app.version}.`;
  $('installUpdate').hidden = !update;
  $('checkUpdate').classList.toggle('secondary', Boolean(update));
}
async function checkUpdate() {
  update ||= undefined; // A failed check must not leave "latest version" on screen.
  try { update = await api.checkUpdate(); } finally { showUpdate(); }
}

function brandButton(label, key, mark) {
  const control = button(label, () => openLink(key), true);
  control.classList.add('brand-button', `brand-button-${mark}`);
  const icon = element('span', undefined, 'button-mark');
  icon.setAttribute('aria-hidden', 'true');
  control.prepend(icon);
  return control;
}

function about() {
  const body = page('About nudlr', `Version ${app.version} · Desktop companion for the nudl project.`, 'about');
  const desktop = surface(element('h2', 'Mark Crowle-Groves'),
    element('p', 'Desktop app developer · distantsoil', 'muted'),
    actions(brandButton('View on GitHub', 'nudlr-repo', 'github'), brandButton('Support on Ko-fi', 'kofi', 'kofi')),
    actions(button('GitHub Sponsors', () => openLink('github-sponsors'), true),
      button('Donate with Stripe', () => openLink('stripe'), true)));
  const updates = surface(element('h2', 'Updates'),
    Object.assign(element('p', '', 'muted'), { id: 'updateStatus', role: 'status' }),
    actions(Object.assign(button('Update and restart', () => work('Downloading the update', api.installUpdate, { stoppable: true })), { id: 'installUpdate' }),
      Object.assign(button('Check for updates', () => work('Checking for updates', checkUpdate)), { id: 'checkUpdate' }),
      button('Release notes', () => openLink('nudlr-release'), true)));
  const upstream = surface(element('h2', 'nudl tool source'),
    element('p', `This tool is based on nudl, created by Andrew Gunnerson. nudlr uses nudl ${app.downloaderVersion} for public vehicle lookup, downloads, resume, and checksum verification.`),
    actions(button('nudl on GitHub', () => openLink('upstream'), true), button('GPL-3.0-only license', () => openLink('upstream-license'), true)));
  const archive = surface(element('h2', 'Private firmware archive'),
    element('p', 'The private archive is independent of the nudl project. Existing account holders can connect under Source & tools.'));
  body.append(
    group('about-grid', desktop, updates),
    group('about-grid', upstream, archive),
    element('p', 'Unofficial software. Not affiliated with Hyundai, Kia, or Genesis.', 'muted'),
  );
  showUpdate();
}

const pages = { home, verify, tools, logs, about };
for (const node of nav) node.onclick = () => { if (!busy) pages[node.dataset.nav](); };
$('wiki').onclick = () => openLink('wiki');
try {
  app = await api.state();
  $('appVersion').textContent = `Version ${app.version}`;
  log = app.logText;
  // WebKitGTK reports "C" under LANG=C.UTF-8, which Intl.Locale rejects; keep the default region.
  let country;
  try { country = new Intl.Locale(navigator.language).region; } catch {}
  if (app.regions.includes(country)) selectors.region = country;
  home();
  if (app.startupWarning) setError(app.startupWarning);
  checkUpdate().catch(() => {}); // Offline is fine at startup; the About page reports errors.
} catch (error) {
  page('Could not open nudlr', 'Close and reopen the app to try again.'); setError(error.message);
}
