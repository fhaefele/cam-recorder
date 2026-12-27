// The buttons for the layout, the panels and the theme. The address keeps the
// layout and the open panel.

const LAYOUTS = {grid: false, large: true};

const $ = id => document.getElementById(id);

/**
 * Connects the buttons with the stage. `panels` holds the button of each panel.
 * `shown(name)` is called with the panel that is open now, or `null`. Returns the
 * function that opens a panel or, with `null`, closes it.
 */
export function setUpView(stage, panels, shown = () => {}) {
  function setLayout(layout) {
    stage.setLayout({isLarge: LAYOUTS[layout]});
    for (const name of Object.keys(LAYOUTS)) $(name).ariaPressed = String(name === layout);
    remember('layout', layout);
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
    remember('panel', wanted);
    shown(wanted);
  }

  for (const layout of Object.keys(LAYOUTS)) $(layout).addEventListener('click', () => setLayout(layout));
  $('fit').addEventListener('click', () => setNative(false));
  $('native').addEventListener('click', () => setNative(true));
  for (const [name, button] of Object.entries(panels)) {
    button.addEventListener('click', () => showPanel($(name).hidden ? name : null));
    $(name).querySelector('.close').addEventListener('click', () => showPanel(null));
  }
  $('theme').addEventListener('click', changeTheme);

  const wish = new URL(location.href).searchParams;
  setLayout(wish.get('layout') in LAYOUTS ? wish.get('layout') : 'grid');
  setNative(false);
  showPanel(wish.get('panel') in panels ? wish.get('panel') : null);
  return showPanel;
}

function remember(name, value) {
  const url = new URL(location.href);
  if (value) url.searchParams.set(name, value);
  else url.searchParams.delete(name);
  history.replaceState(history.state, '', url);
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
