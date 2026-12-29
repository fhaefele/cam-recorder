import {Commands} from './commands.js';
import {Fields} from './fields.js';
import {Region} from './region.js';

const $ = id => document.getElementById(id);
const say = (id, text) => {
  if ($(id).textContent !== text) $(id).textContent = text;
};

function list(id, messages) {
  $(id).replaceChildren(...messages.map(textContent => Object.assign(document.createElement('li'), {textContent})));
}

function phase(status) {
  if (status.waiting_for_input) return 'Locking · waiting for the trigger input';
  return {
    Locked: 'Locked',
    Draining: 'Unlocking · finishing accepted recordings',
    Unlocked: 'Unlocked · recording paused',
    Applying: 'Applying · recording paused',
    ChangingPreview: 'Changing preview · recording paused',
    Locking: 'Locking · waiting for fresh history',
    Stopping: 'Stopping',
  }[status.phase];
}

function progress(status, commands) {
  if (commands.sending) return 'Sending request…';
  // A receipt confirms acceptance only. A second controller may already
  // have started a different operation by the time our result arrives.
  const messages = [];
  if (commands.retry) messages.push('Answer lost. The request may have been accepted.');
  const latest = status.operation;
  const own = status.outcome;
  const describe = operation => [operation.name, operation.state, operation.message].filter(Boolean).join(' · ');
  // The Lock command can complete before fresh history is available.
  // Show the actual lock phase instead.
  if (own && own.name !== 'lock' && own.client === commands.client && own.id === commands.operation?.id
      && (latest?.client !== own.client || latest?.id !== own.id)) {
    messages.push('Your request · ' + describe(own));
  }
  if (latest && latest.name !== 'lock') messages.push(describe(latest));
  return messages.join(' — ');
}

function describe([kind, values]) {
  if (kind === 'lower-rate') return `Lower rate to ${values} Hz`;
  const cameras = Object.entries(values).map(([name, value]) => `${name} ${value}`).join(' · ');
  return kind === 'shorter-exposure' ? `Shorter exposure (µs) · ${cameras}` : `Smaller region · ${cameras}`;
}

function durations({frame_rate_hz: rate, pre_trigger_frames: pre, post_trigger_frames: post}, maximum) {
  if (!(rate > 0) || !Number.isFinite((pre + post) / rate)
      || !Number.isSafeInteger(pre) || pre < 0 || !Number.isSafeInteger(post) || post < 1
      || pre + post > maximum) return 'Check the frame rate and frame counts.';
  const duration = frames => {
    const seconds = frames / rate;
    return seconds >= 1 ? Number(seconds.toPrecision(5)) + ' s'
      : Number((seconds * 1000).toPrecision(5)) + ' ms';
  };
  return `${duration(pre)} before · ${duration(post)} from trigger`;
}

export class SettingsPanel {
  constructor(stage, controlChanged) {
    this.stage = stage;
    this.commands = new Commands(() => {
      controlChanged();
      this.render();
    }, () => this.fields.undo());
    this.region = new Region($('region'), $('region-hint'), rect => this.fields.edit(rect), () => this.draw());
    $('edit-region').addEventListener('click', () => {
      this.draw();
      if (!$('edit-region').disabled) this.commands.send({'edit-region': this.fields.selected});
    });
    $('end-region-edit').addEventListener('click', () => this.commands.send('end-region-edit'));
    for (const action of ['claim', 'take-over', 'release', 'unlock', 'discard', 'apply', 'lock', 'save', 'reload']) {
      $(action).addEventListener('click', () => this.commands.send(action));
    }
    $('stage-edits').addEventListener('click', () => {
      const draft = this.fields.draft(this.commands.status, name => this.select(name));
      if (draft) this.commands.send({stage: draft});
    });
    $('undo-edits').addEventListener('click', () => this.fields.undo());
    $('retry').addEventListener('click', () => this.commands.submit(this.commands.retry));
    $('export').addEventListener('click', async () => {
      this.exporting = true;
      this.render();
      say('export-error', '');
      try {
        await this.commands.download();
      } catch (error) {
        say('export-error', error.message);
      } finally {
        this.exporting = false;
        this.render();
      }
    });
  }

  update(session, generation, shared) {
    // Shared presentation controls remain visible with the sidebar closed.
    this.commands.update(document.hidden ? null : session, shared || !$('settings').hidden, generation);
    if ($('settings').hidden || !this.fields) return;
    this.fields.select(this.stage.selected);
    this.draw();
  }

  select(name) {
    this.stage.select(name);
    this.fields.select(this.stage.selected);
    this.draw();
  }

  draw() {
    const {fresh, status, confirmedAt} = this.commands;
    const card = fresh && !$('settings').hidden && !document.hidden ? this.stage.selectedCard : null;
    this.region.update(card, status, this.fields, this.editable, confirmedAt);
    $('edit-region').disabled = !this.region.enabled || this.fields.dirty
      || status.cameras.state !== 'Verified' || !this.stage.shared.selectionConfirmed;
  }

  render() {
    const commands = this.commands;
    const {status, ready, mine, refusal, retry} = commands;
    $('show-settings').hidden = commands.available !== true;
    const warning = commands.available === false ? 'Settings are unavailable for this run.'
      : !commands.active ? 'Disconnected. Settings may be out of date.'
      : commands.issue || (!commands.fresh ? 'Checking current settings…' : '');
    say('settings-link', warning);
    if (!status) return;
    // Commands checks both the tuning run and Live session before publishing a reply.
    if (commands.fresh && status.session_file) {
      say('session-file', status.session_file);
      $('session-source').hidden = false;
    }
    $('settings-content').hidden = false;
    this.fields ??= new Fields({
      commonFields: $('common-fields'), cameraFields: $('camera-fields'),
      regionFields: $('region-fields'), choices: $('settings-camera'),
    }, status, order => commands.send(order), () => this.render(), name => this.select(name));
    const {fields} = this;
    fields.select(this.stage.selected);
    fields.sync(status);
    const maximum = status.limits.max_window_frames;
    const source = fields.dirty ? 'Local' : 'Draft';
    say('draft-window', source + ' · ' + durations(fields.commonValues, maximum));
    say('applied-window', 'Last applied · ' + durations(status.applied, maximum));
    say('window-limit', maximum ? `Up to ${maximum} frames in total, before and from the trigger combined.` : '');

    const other = status.controller && status.controller !== commands.client;
    const verified = status.cameras.state === 'Verified';
    const unapplied = status.has_unapplied_changes;
    const controlled = ready && !retry && mine;
    const unlocked = controlled && status.phase === 'Unlocked' && status.operation?.state !== 'running';
    const settled = unlocked && !fields.dirty && !unapplied;
    this.editable = unlocked && !fields.stale;
    fields.enable(this.editable);
    this.draw();
    const previewing = status.cameras.state === 'Previewing';
    const target = status.cameras.camera;
    $('edit-region').hidden = previewing;
    $('end-region-edit').hidden = !previewing;
    $('end-region-edit').disabled = !previewing || !unlocked || fields.dirty;
    say('region-status', previewing
      ? `Full sensor · ${target}. Stage or undo local edits, then restore the applied view. The draft stays unchanged on restore.`
      : 'Showing the full sensor restarts the cameras for framing. Lock resumes recording after you restore the applied view.');

    say('phase', commands.fresh ? phase(status) : 'Checking recording state…');
    const cameraState = previewing ? `Previewing ${target} · full sensor` : status.cameras.state;
    say('verification', [`Revision ${status.revision}`, commands.fresh ? cameraState : 'Camera state unknown', status.cameras.message]
      .filter(Boolean).join(' · '));
    $('verification').toggleAttribute('data-warning', !verified || !commands.fresh);
    say('pending-changes', unapplied ? 'Draft changes are not applied.' : 'No staged changes.');
    say('controller', !commands.fresh ? 'Checking control…' : mine ? 'This tab has control.' : other ? `Controlled by tab ${status.controller}`
      : status.controller ? 'Renew control to continue.' : 'No tab has control.');
    $('claim').hidden = Boolean(mine || other);
    $('take-over').hidden = !other;
    $('release').hidden = !mine;
    $('unlock').hidden = !mine || !['Locked', 'Locking'].includes(status.phase);
    $('claim').disabled = $('take-over').disabled = !ready || Boolean(retry);
    $('release').disabled = $('unlock').disabled = !controlled || fields.dirty;
    $('retry').hidden = !retry;
    $('retry').disabled = !ready || commands.sending;
    say('operation', progress(status, commands));
    say('command-error', refusal?.message ?? '');

    const local = fields.stale ? 'Settings changed elsewhere. Undo the local edits and review the current draft.'
      : fields.dirty ? 'Local edits in this tab only. Stage them before applying.' : '';
    say('local-changes', local);
    $('stage-edits').disabled = !this.editable || !fields.dirty;
    $('undo-edits').disabled = !fields.dirty || commands.sending || Boolean(retry);
    $('discard').disabled = !unlocked || fields.dirty || !unapplied;
    $('apply').disabled = !unlocked || fields.dirty || status.invalid.length > 0
      || !(verified && unapplied || status.cameras.state === 'Unverified');
    $('lock').disabled = !settled || !verified;
    $('save').disabled = $('reload').disabled = !settled;
    $('export').disabled = !ready || Boolean(this.exporting);

    const file = status.file;
    const fileState = file.state === 'Unknown' ? 'File contents unknown'
      : file.state === 'NotSynced' ? 'Save not synced to disk'
      : status.has_unsaved_changes ? 'Applied settings differ from the last saved file'
      : 'Applied settings match the last saved file';
    say('file-state', [fileState, file.message].filter(Boolean).join(' · '));
    $('file-state').toggleAttribute('data-warning', file.state !== 'Known' || status.has_unsaved_changes);

    if (this.version !== status.version.number || this.refusal !== refusal) {
      this.version = status.version.number;
      this.refusal = refusal;
      this.diagnostics(status, refusal);
    }
    for (const button of $('suggestions').children) button.disabled = !unlocked || fields.dirty;
  }

  diagnostics(status, refusal) {
    const {last_apply: last, conflict} = status;
    say('last-apply', last ? ['Last Apply', last.message, last.changes.join(', ')].filter(Boolean).join(' · ') : '');
    list('rounded', status.rounded.map(({message}) => message));
    const errors = [...(refusal?.fields ?? []), ...status.invalid, ...(conflict?.errors ?? [])];
    const messages = errors.map(({message}) => message);
    if (conflict?.highest_rate_hz) messages.push(`Maximum rate ${conflict.highest_rate_hz} Hz`);
    list('field-errors', [...new Set(messages)]);
    $('suggestions').replaceChildren(...(conflict?.suggestions ?? []).map(suggestion => {
      const entry = Object.entries(suggestion)[0];
      const button = document.createElement('button');
      button.textContent = describe(entry);
      button.addEventListener('click', () => this.commands.send({'use-suggestion': entry[0]}));
      return button;
    }));
  }
}
