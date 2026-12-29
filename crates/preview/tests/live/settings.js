// Fixed settings answers for the page tests. The images and /api/state
// still come from the simulated Live recorder.
(() => {
  const limits = {
    pixel_formats: ['Mono8', 'Mono12'],
    exposure_time_us: {lowest: 10, highest: 10000, step: 1},
    offset_x: {lowest: 0, highest: 119, step: 4},
    offset_y: {lowest: 0, highest: 79, step: 4},
    width: {lowest: 4, highest: 120, step: 4},
    height: {lowest: 4, highest: 80, step: 4},
  };
  const camera = {
    roi: [0, 0, 120, 80], exposure_time_us: 1000, gain_db: 1.5, black_level: 0,
    gamma: 1, reverse_horizontal: false, reverse_vertical: false, orientation_degrees: 90,
  };
  const values = {
    pixel_format: 'Mono8', frame_rate_hz: 200, pre_trigger_frames: 5, post_trigger_frames: 5,
    cameras: {camera1: camera, camera2: {...camera, orientation_degrees: 0}},
  };
  const run = '0123456789abcdef0123456789abcdef';
  const lease = {run, number: '18446744073709551614'};
  const state = window.fixture = {
    version: {run, number: '9007199254740993'}, controller: null, phase: 'Locked',
    cameras: {state: 'Verified'}, revision: 1, file: {state: 'Known'},
    applied: values, saved: values, draft: values, has_unapplied_changes: false, has_unsaved_changes: false,
    rounded: [], invalid: [], conflict: null, waiting_for_input: false, operation: null, last_apply: null,
    limits: {
      cameras: {camera1: limits, camera2: limits},
      frame_rate_hz: {lowest: 1, highest: 500, step: null}, max_window_frames: 100000,
    },
  };
  window.advance = () => state.version = {run, number: String(BigInt(state.version.number) + 1n)};
  window.sent = [];
  window.byId = id => document.getElementById(id);
  window.field = name => document.getElementsByName(name)[0];
  window.edit = (name, value) => {
    field(name).value = value;
    field(name).dispatchEvent(new Event('input', {bubbles: true}));
  };
  window.pointer = (kind, x, y) => {
    const canvas = byId('region');
    const box = canvas.getBoundingClientRect();
    canvas.setPointerCapture = () => {};
    canvas.dispatchEvent(new PointerEvent(kind, {
      isPrimary: true, pointerId: 7, button: 0,
      clientX: box.x + box.width * x, clientY: box.y + box.height * y,
    }));
  };
  const receipts = new Map();
  const original = window.fetch;
  window.fetch = async (target, options) => {
    if (target === '/api/tuning/tuned-session.toml') {
      if (window.replaced) state.revision++;
      return new Response('schema_version = 2');
    }
    if (!String(target).startsWith('/api/tuning')) return original(target, options);
    if (options.method !== 'POST') {
      if (window.starting) {
        window.probed = true;
        return Response.json({error: 'camera tuning is starting'}, {status: 503});
      }
      if (window.offline) throw Error('Disconnected');
      const answer = Response.json(state);
      if (window.delayRead) await new Promise(resolve => window.resumeRead = resolve);
      return answer;
    }
    const order = JSON.parse(options.body);
    const {client, id, request} = order;
    sent.push(order);
    if (receipts.has(id)) return Response.json(receipts.get(id));
    const refuse = (message, fields = []) => Response.json({
      accepted: false, version: state.version, reason: 'InvalidSettings', message, fields,
    });
    if (order.version.run !== run || order.version.number !== state.version.number) return refuse('Old version');
    const claim = request === 'claim' || request === 'take-over';
    if (claim) state.controller = client;
    else if (state.controller !== client || order.lease.run !== run || order.lease.number !== lease.number) {
      return refuse('Wrong lease');
    }
    if (request === 'release') state.controller = null;
    if (request === 'unlock') state.phase = 'Unlocked';
    const previewCamera = request['edit-region'];
    if (previewCamera || request === 'end-region-edit') {
      state.phase = 'ChangingPreview';
      state.cameras = {state: 'Changing'};
      window.finishRegion = () => {
        state.phase = 'Unlocked';
        state.cameras = previewCamera ? {state: 'Previewing', camera: previewCamera} : {state: 'Verified'};
        advance();
      };
    }
    if (request.stage) {
      if (request.stage.cameras.camera1.gain_db < 0) {
        return refuse('Invalid gain', [{field: 'camera1.gain_db', message: 'Gain must be positive'}]);
      }
      state.draft = request.stage;
      state.has_unapplied_changes = true;
    }
    if (request === 'apply' && window.takeoverOnApply) {
      state.controller = 'other';
      state.operation = {client: 'other', id, name: 'stage', state: 'complete'};
      state.outcome = {client, id, name: 'apply', state: 'failed', message: 'not verified'};
      state.cameras = {state: 'Unverified', message: 'restoration failed'};
    } else if (request === 'apply') {
      state.applied = state.draft;
      state.has_unapplied_changes = false;
      state.has_unsaved_changes = true;
      state.revision++;
    }
    if (request === 'lock') {
      state.phase = 'Locking';
      state.operation = {client, id, name: 'lock', state: 'complete', message: null};
    }
    const receipt = {accepted: true, version: advance(), lease: claim ? lease : null};
    receipts.set(id, receipt);
    if (window.dropAnswer) {
      window.dropAnswer = false;
      throw Error('Lost');
    }
    return Response.json(receipt);
  };
})();
