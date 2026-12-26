// Runs before the page is drawn: the theme, and a message if the rest fails.
'use strict';
{
  const page = document.documentElement;
  try {
    const theme = localStorage.getItem('cam-recorder-theme');
    if (theme === 'light' || theme === 'dark') page.dataset.theme = theme;
  } catch {
    // Without storage the theme of the system stays.
  }
  const failed = () => {
    const message = document.querySelector('#startup > span');
    if (message) message.textContent = 'The viewer could not start. Reload this page to try again.';
  };
  addEventListener('error', failed, true);
  addEventListener('unhandledrejection', failed);
}
