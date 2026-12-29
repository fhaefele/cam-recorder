// Shared navigation, sidebar panels and theme.

const $ = id => document.getElementById(id);

/**
 * Connects the buttons with the stage. `panels` holds the button of each panel.
 * `shown(name)` is called with the panel that is open now, or `null`. Returns the
 * function that opens a panel or, with `null`, closes it.
 */
export function setUpView(stage, panels, shown = () => {}) {
  const layouts = $('layouts').querySelectorAll('a');
  const pages = $('rail').querySelectorAll('a[data-page]');
  const wish = new URLSearchParams(location.search);
  let layout = wish.get('layout') === 'large' ? 'large' : 'grid';
  let panel = null;

  function remember() {
    // Keep the current tab's history entry, including the Player's selection.
    const url = new URL(location.href);
    url.searchParams.set('layout', layout);
    if (panel) url.searchParams.set('panel', panel);
    else url.searchParams.delete('panel');
    history.replaceState(history.state, '', url);

    // Build fresh addresses from the page paths. Only the adjustments panel
    // exists on both pages. Other query values and fragments stay in this tab.
    for (const link of layouts) link.href = address(link.pathname, link.id, panel);
    for (const link of pages) {
      const shared = link.pathname === location.pathname || panel === 'adjustments';
      link.href = address(link.pathname, layout, shared ? panel : null);
    }
  }

  function showLayout() {
    stage.setLayout({isLarge: layout === 'large'});
    for (const link of layouts) link.ariaCurrent = link.id === layout ? 'true' : null;
  }

  function setNative(isNative) {
    stage.setLayout({isNative});
    $('native').ariaPressed = String(isNative);
    $('fit').ariaPressed = String(!isNative);
  }

  /** One panel at a time, or none. */
  function showPanel(wanted) {
    for (const [name, button] of Object.entries(panels)) {
      if ($(name).contains(document.activeElement) && name !== wanted) button.focus();
      $(name).hidden = name !== wanted;
      button.ariaExpanded = String(name === wanted);
    }
    panel = wanted;
    remember();
    shown(wanted);
  }

  for (const link of layouts) {
    link.addEventListener('click', event => {
      if (event.defaultPrevented || event.button !== 0 || event.ctrlKey || event.metaKey
          || event.shiftKey || event.altKey) return;
      event.preventDefault();
      layout = link.id;
      showLayout();
      remember();
    });
  }
  $('fit').addEventListener('click', () => setNative(false));
  $('native').addEventListener('click', () => setNative(true));
  for (const [name, button] of Object.entries(panels)) {
    button.addEventListener('click', () => showPanel($(name).hidden ? name : null));
    $(name).querySelector('.close').addEventListener('click', () => showPanel(null));
  }
  $('theme').addEventListener('click', changeTheme);

  showLayout();
  setNative(false);
  const initial = wish.get('panel');
  showPanel(Object.hasOwn(panels, initial) ? initial : null);
  return showPanel;
}

function address(path, layout, panel) {
  const query = new URLSearchParams({layout});
  if (panel) query.set('panel', panel);
  return `${path}?${query}`;
}

function changeTheme() {
  const page = document.documentElement;
  const current = page.dataset.theme ?? (matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light');
  page.dataset.theme = current === 'dark' ? 'light' : 'dark';
  try {
    localStorage.setItem('cam-recorder-theme', page.dataset.theme);
  } catch {
    // Without storage the choice lasts until the page is closed.
  }
}
