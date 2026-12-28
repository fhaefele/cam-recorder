// One identity for this page load. A duplicate tab must claim its own lease.
const endpoint = '/api/tuning';

async function read(path, options = {}) {
  const response = await fetch(path, {signal: AbortSignal.timeout(3500), ...options});
  if (!response.ok) {
    const {error} = await response.json();
    throw Object.assign(Error(error), {status: response.status});
  }
  return response.json();
}

function valid(counter) {
  return typeof counter?.run === 'string' && /^[a-f0-9]{32}$/i.test(counter.run)
    && typeof counter.number === 'string' && /^\d{1,20}$/.test(counter.number);
}

export class Commands {
  client = crypto.randomUUID();
  available = null;
  status = null;
  lease = null;
  version = null;
  issue = '';
  refusal = null;
  retry = null;
  operation = null;
  sending = false;
  refreshing = false;
  active = false;
  next = 0;
  visit = 0;
  fresh = false;

  constructor(changed, staged) {
    this.changed = changed;
    this.staged = staged;
  }

  get ready() {
    return this.active && this.fresh && !this.sending && this.status?.phase !== 'Stopping';
  }

  get mine() {
    return this.status?.controller === this.client && this.lease !== null;
  }

  // A controlled tab cannot fall back to an unclaimed edit after losing
  // its lease. The recorder also checks these fields when the edit arrives.
  presentation(generation) {
    if (!this.ready || this.retry || this.generation !== generation) return null;
    const {controller, version, unclaimed_epoch} = this.status;
    const identity = {client: this.client, run: version.run};
    if (controller) return this.mine ? {...identity, lease: this.lease.number} : null;
    if (this.lease || typeof unclaimed_epoch !== 'string') return null;
    return {...identity, unclaimed_epoch};
  }

  // Probe once, then follow control changes whenever Live needs them.
  update(session, visible, generation) {
    const active = Boolean(session && this.available !== false && (visible || this.available === null));
    if (active !== this.active || generation !== this.generation) {
      this.generation = generation;
      this.active = active;
      this.visit++;
      this.fresh = false;
      this.next = 0;
      this.changed();
    }
    if (!active || this.sending || this.refreshing || performance.now() < this.next) return;
    this.refresh(session);
  }

  async refresh(session) {
    this.refreshing = true;
    const before = this.operation;
    const visit = this.visit;
    try {
      const query = before ? '?' + new URLSearchParams({client: this.client, id: before.id}) : '';
      const state = await read(endpoint + query);
      if (!valid(state.version)) throw Error('The settings version is missing.');
      // Settings identifies a run but not the Live generation. Check both
      // sides of changes in geometry or control before using any pixels.
      const checkView = !this.fresh || state.controller !== this.status?.controller
        || state.revision !== this.status?.revision || state.cameras.state !== this.status?.cameras.state
        || state.cameras.camera !== this.status?.cameras.camera;
      if (checkView) {
        const live = await read('/api/state');
        if (live.session !== session) throw Error('The session changed. Reload the page.');
        if (live.generation !== this.generation) throw Error('Waiting for the new camera view…');
      }
      // A receipt can overtake a read already in flight.
      if (before !== this.operation || this.sending || visit !== this.visit) return;
      this.observe(state.version);
      if (checkView) this.confirmedAt = performance.now();
      this.available = true;
      this.status = state;
      this.issue = '';
      this.fresh = true;
      if (state.controller !== this.client) this.lease = null;
    } catch (error) {
      if (before !== this.operation || this.sending || visit !== this.visit) return;
      if (this.available === null && error.status === 404) this.available = false;
      this.issue = error.message;
      this.fresh = false;
    } finally {
      this.refreshing = false;
      this.next = performance.now() + (before === this.operation && visit === this.visit ? 500 : 0);
      this.changed();
    }
  }

  observe(version) {
    if (!valid(version)) throw Error('The answer has no settings version.');
    if (this.version) {
      if (version.run !== this.version.run) throw Error('The run changed. Reload the page.');
      if (BigInt(version.number) < BigInt(this.version.number)) throw Error('Waiting for current settings…');
    }
    this.version = version;
  }

  send(request) {
    const claim = request === 'claim' || request === 'take-over';
    if (!this.ready || this.retry || (!claim && !this.mine)) return;
    const order = {client: this.client, id: crypto.randomUUID(), version: this.status.version, request};
    if (!claim) order.lease = this.lease;
    this.submit(order);
  }

  // A lost answer never turns into a new request with a newer version.
  async submit(order) {
    if (!this.ready || !order) return;
    this.operation = order;
    this.sending = true;
    this.fresh = false;
    this.refusal = null;
    this.changed();
    try {
      const receipt = await read(endpoint, {
        method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify(order),
      });
      if (!valid(receipt.version) || receipt.version.run !== order.version.run
          || typeof receipt.accepted !== 'boolean') throw Error('Check the recorder.');
      // Replaying an accepted command returns its original receipt, including
      // its original version. Never roll the displayed state back to it.
      if (BigInt(receipt.version.number) >= BigInt(this.version.number)) this.observe(receipt.version);
      if (receipt.accepted) {
        if (order.request === 'claim' || order.request === 'take-over') {
          if (!valid(receipt.lease) || receipt.lease.run !== order.version.run) throw Error('Control is uncertain.');
          this.lease = receipt.lease;
        }
        if (order.request === 'release') this.lease = null;
        if (order.request.stage) this.staged();
      } else {
        this.refusal = receipt;
        if (receipt.reason === 'NotInControl') this.lease = null;
      }
      this.retry = null;
    } catch (error) {
      this.issue = error.message;
      this.retry = order;
    } finally {
      this.sending = false;
      this.next = 0;
      this.changed();
    }
  }

  // The download route exports the current revision. Do not hand its bytes
  // to the operator if the run or applied revision changed during the fetch.
  async download() {
    const {version, revision} = this.status;
    const response = await fetch(endpoint + '/tuned-session.toml', {signal: AbortSignal.timeout(5000)});
    if (!response.ok) throw Error('The recorder could not export the session.');
    const content = await response.blob();
    const after = await read(endpoint);
    if (after.version.run !== version.run || after.revision !== revision) {
      throw Error('Settings changed during export. Check the revision and export again.');
    }
    const link = document.createElement('a');
    link.download = 'tuned-session.toml';
    link.href = URL.createObjectURL(content);
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 5000);
  }
}
