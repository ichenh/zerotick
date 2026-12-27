// Exercise the actual event handlers with local, scripted Tauri replies.
// No WebView, hardware, network requests, shell launches or system writes.
import test, { afterEach } from "node:test";
import assert from "node:assert/strict";
import { setImmediate as settle } from "node:timers/promises";
import { t } from "../../src/i18n.js";
import {
  applyUsbProgress, bindToolkitHandlers, escapeHtml, renderAudioReport, renderBluetoothReport,
  renderDevicesReport, renderNetworkReport, renderPortScan,
} from "../../src/panels.js";

const elements = new Map();
function element(id) {
  if (!elements.has(id)) elements.set(id, control());
  return elements.get(id);
}
function control(selector = "", dataset = {}) {
  const listeners = new Map();
  return {
    listeners, dataset, disabled: false, isConnected: true, innerHTML: "", buttons: [],
    classList: { contains: (name) => selector === "." + name, add() {}, remove() {} },
    addEventListener(event, handler) { listeners.set(event, handler); },
    setAttribute() {}, removeAttribute() {}, querySelector() { return null; },
    querySelectorAll() { return this.buttons; },
    insertAdjacentHTML(_, html) { this.innerHTML += html; },
    closest(query) { return query === selector ? this : null; },
  };
}

const queue = [];
const calls = [];
const notices = [];
const respond = (command, result) => queue.push({ command, result });
const body = control();
globalThis.document = {
  ...control(), body, documentElement: control(), getElementById: element,
  hasFocus: () => true, hidden: false,
};
globalThis.window = {
  ...control(), setTimeout: (fn) => fn(),
  __TAURI_INTERNALS__: {
    invoke(name, args) {
      const reply = queue.shift();
      calls.push({ name, args, expected: reply?.command });
      if (!reply || reply.command !== name) throw new Error("Unexpected IPC " + name);
      return typeof reply.result === "function" ? reply.result(args) : reply.result;
    },
  },
};
globalThis.requestAnimationFrame = (handler) => handler();
bindToolkitHandlers({ showToast: (...args) => notices.push(args) });

async function fire(target, event = "click") {
  const el = typeof target === "string" ? element(target) : target;
  const handler = (typeof target === "string" ? el : body).listeners.get(event);
  assert.ok(handler, "missing " + event + " handler");
  await handler({ target: el, currentTarget: el });
  await settle();
}
afterEach(() => {
  const received = calls.splice(0);
  const pending = queue.splice(0);
  notices.length = 0;
  for (const el of elements.values()) el.buttons = [];
  for (const { name, expected } of received) assert.equal(name, expected);
  assert.deepEqual(pending.map((q) => q.command), []);
});

const audio = element("audio-result");
const output = {
  name: "USB <DAC>", id: "speaker", kind: "playback", category: "speakers",
  is_default: true, multimedia_default: true, is_muted: false, volume_percent: 42,
};
const services = { issues: [], services: ["Audiosrv", "AudioEndpointBuilder"].map((name) =>
  ({ name, label_id: "audio", state: "Running", start_mode: "Auto" })) };
const ready = { services, playback: [output], capture: [], one_click_available: true };
const split = { ...ready, playback: [
  { ...output, multimedia_default: false }, { ...output, id: "dock", is_default: false },
] };

test("audio roles, partial controls and fallback-only records", () => {
  renderAudioReport(ready);
  assert.match(audio.className, /result-ok/);
  assert.match(audio.innerHTML, /USB &lt;DAC&gt;/);
  renderAudioReport(split);
  assert.ok(audio.innerHTML.includes(t("toolkit.audio.roleMismatch")));
  assert.equal(audio.innerHTML.match(/btn-audio-default/g).length, 2);
  renderAudioReport({ ...ready, playback: [{ ...output, volume_percent: null, category: "new-driver" }] });
  assert.match(audio.innerHTML, /btn-audio-mute/);
  assert.doesNotMatch(audio.innerHTML, /audio-volume-slider/);
  renderAudioReport({ ...ready, playback: [{ ...output, is_muted: null }] });
  assert.doesNotMatch(audio.innerHTML, /btn-audio-mute/);
  assert.match(audio.innerHTML, /audio-volume-slider/);
  renderAudioReport({ ...ready, one_click_available: false, registry_fallback: true,
    playback: [{ ...output, registry_only: true }] });
  assert.doesNotMatch(audio.innerHTML, /btn-audio-default|audio-volume-slider|btn-audio-mute/);
  assert.match(audio.className, /result-warn/);
});

test("unavailable service and default reads never certify working audio", () => {
  for (const partial of [{ role_errors: ["denied"] }, { service_error: "offline" },
    { services: { issues: [], services: [] } },
    { capture: [{ ...output, kind: "capture", id: "mic", multimedia_default: false }] }]) {
    renderAudioReport({ ...ready, ...partial });
    assert.match(audio.className, /result-warn/);
    assert.match(audio.innerHTML, /USB &lt;DAC&gt;/);
  }
});

test("returning from Windows sound settings checks defaults once", async () => {
  respond("open_sound_settings");
  await fire("btn-audio-settings");
  assert.equal(notices.at(-1)[0], t("toolkit.audio.settingsHint"));
  document.hidden = true;
  window.listeners.get("focus")();
  assert.equal(calls.length, 1);
  respond("diagnose_audio", split);
  document.hidden = false;
  document.listeners.get("visibilitychange")();
  window.listeners.get("focus")();
  await settle();
  assert.ok(audio.innerHTML.includes(t("toolkit.audio.roleMismatch")));
});

test("a delayed report cannot undo a newer selection", async () => {
  const pending = Promise.withResolvers();
  respond("diagnose_audio", pending.promise);
  const first = fire("btn-audio-scan");
  respond("diagnose_audio", split);
  await fire("btn-audio-scan");
  pending.resolve(ready);
  await first;
  assert.ok(audio.innerHTML.includes(t("toolkit.audio.roleMismatch")));
});

const volumeReply = (percent, step = null, confirmed = true) => ({ percent, step, confirmed });

test("only the current slider receives the verified hardware step", async () => {
  const slider = control(".audio-volume-slider", { id: output.id });
  slider.value = "42";
  respond("set_audio_volume", volumeReply(41));
  await fire(slider, "change");
  assert.equal(slider.value, "41");
  const pending = Promise.withResolvers();
  respond("set_audio_volume", pending.promise);
  const request = fire(slider, "change");
  slider.value = "70";
  pending.resolve(volumeReply(40));
  await request;
  assert.equal(slider.value, "70");
});

test("invalid driver values cannot certify audio or enable controls", () => {
  for (const volume_percent of [NaN, Infinity, 101, -1, "42", 33.5]) {
    renderAudioReport({ ...ready, playback: [{ ...output, mode: "vendor-mode", volume_percent }] });
    assert.match(audio.className, /result-warn/);
    assert.doesNotMatch(audio.innerHTML, /audio-volume-slider|audio-exclusive-toggle/);
    assert.match(audio.innerHTML, /btn-audio-mute/);
  }
  renderAudioReport({ ...ready, playback: [{ ...output, volume_percent: 1, mode: "exclusive" }] });
  assert.match(audio.className, /result-ok/);
  assert.match(audio.innerHTML, /audio-exclusive-toggle/);
});

test("identical headset names keep separate playback and recording roles", () => {
  const capture = { ...output, id: "mic", kind: "capture", category: "headset", mode: "exclusive" };
  renderAudioReport({ ...ready, capture: [capture], playback: [output, { ...output, id: "second", is_default: false, multimedia_default: false }] });
  assert.equal(audio.innerHTML.match(/USB &lt;DAC&gt;/g).length, 3);
  assert.match(audio.innerHTML, /data-id="mic" data-kind="capture" disabled/);
  assert.match(audio.innerHTML, /data-id="second" data-kind="playback">/);
  assert.doesNotMatch(audio.innerHTML, /audio-exclusive-toggle/);
});

test("a slow DAC receives the last committed change without competing writes", async () => {
  const slider = control(".audio-volume-slider", { id: "usb" });
  const first = Promise.withResolvers();
  slider.value = "40";
  respond("set_audio_volume", first.promise);
  const request = fire(slider, "change");
  for (const value of ["80", "70", "60"]) {
    slider.value = value;
    await fire(slider, "change");
  }
  assert.equal(calls.length, 1);
  respond("set_audio_volume", volumeReply(59));
  first.resolve(volumeReply(41));
  await request;
  assert.deepEqual(calls.map((c) => c.args.percent), [40, 60]);
  assert.equal(slider.value, "59");
});

test("unplug or replacement cancels a pending volume change", async () => {
  for (const unplug of [true, false]) {
    const slider = control(".audio-volume-slider", { id: "usb" });
    const pending = Promise.withResolvers();
    slider.value = "40";
    respond("set_audio_volume", pending.promise);
    const request = fire(slider, "change");
    slider.value = "75";
    await fire(slider, "change");
    if (unplug) slider.isConnected = false;
    else slider.dataset.id = "replacement";
    pending.resolve(volumeReply(41));
    await request;
    assert.equal(slider.value, "75");
  }
  assert.equal(calls.length, 2);
});

function volumeTrack(kind, percent, index = 4, count = 16) {
  const track = control(".audio-level-track", { id: "dac", kind, index: String(index), count: String(count) });
  const slider = percent === null ? null : control(".audio-volume-slider", { id: "dac" });
  if (slider) Object.assign(slider, { value: String(percent), parentElement: track });
  const value = control();
  const fine = control();
  const buttons = ["down", "up"].map((direction) => {
    const button = control(".btn-audio-step", { direction });
    button.closest = (selector) => selector === ".btn-audio-step" ? button
      : selector === ".audio-level-track" ? track : null;
    return button;
  });
  track.buttons = buttons;
  track.querySelector = (selector) => {
    if (selector === ".audio-volume-slider") return slider;
    if (selector === ".audio-step-value" && slider && count > 101) return fine;
    return selector === (slider ? ".audio-volume-value" : ".audio-step-value") ? value : null;
  };
  return { track, slider, value, fine, down: buttons[0], up: buttons[1] };
}

test("missing step capability never removes the scalar or invents a percentage", () => {
  for (const step of [undefined, { count: 1, index: 0 }, { count: 2, index: 2 },
    { count: 16, index: -1 }, { count: 0x100000000, index: 0 }]) {
    renderAudioReport({ ...ready, playback: [{ ...output, volume_step: step }] });
    assert.match(audio.innerHTML, /audio-volume-slider/);
    assert.doesNotMatch(audio.innerHTML, /btn-audio-step/);
  }
  const device = { ...output, volume_percent: null, volume_step: { index: 0, count: 16 } };
  renderAudioReport({ ...ready, playback: [device] });
  assert.match(audio.className, /result-warn/);
  assert.match(audio.innerHTML, /data-direction="down"[^>]* disabled/);
  assert.match(audio.innerHTML, /0 \/ 15/);
  assert.doesNotMatch(audio.innerHTML, /audio-volume-slider/);
  renderAudioReport({ ...ready, playback: [{ ...device, registry_only: true }] });
  assert.doesNotMatch(audio.innerHTML, /btn-audio-step/);
});

test("coarse scalar mismatch shows the requested and observed volumes without a second write", async () => {
  const { slider, track, value } = volumeTrack("playback", 41);
  respond("set_audio_volume", volumeReply(37, { index: 5, count: 16 }, false));
  await fire(slider, "change");
  assert.equal(calls.length, 1);
  assert.equal(slider.value, "37");
  assert.equal(value.textContent, "37%");
  assert.equal(track.dataset.index, "5");
  assert.deepEqual(notices.at(-1), [t("toolkit.audio.volumeObserved", { requested: 41, actual: 37 }), true]);
});

test("one native step is independent of percent spacing on playback and capture devices", async () => {
  for (const [kind, count, index, before, after] of [
    ["playback", 16, 14, 84, 100], ["capture", 256, 12, 5, 5], ["capture", 33, 6, null, null],
    ["playback", 51, 24, 48, 50], ["capture", 51, 0, 0, 2],
  ]) {
    const { track, slider, value, fine, up, down } = volumeTrack(kind, before, index, count);
    const response = Promise.withResolvers();
    respond("step_audio_volume", response.promise);
    const action = fire(up);
    assert.ok(down.disabled && up.disabled);
    if (slider) assert.ok(slider.disabled);
    await fire(up);
    response.resolve(volumeReply(after, { index: index + 1, count }));
    await action;
    assert.deepEqual(calls.at(-1).args, { deviceId: "dac", kind, displayed: { index, count }, increase: true });
    assert.equal(track.dataset.index, String(index + 1));
    if (count > 101) assert.equal(fine.textContent, `${index + 1} / ${count - 1}`);
    assert.equal(value.textContent, after === null ? `${index + 1} / ${count - 1}` : after + "%");
    assert.equal(up.disabled, index + 2 === count);
    if (up.disabled) await fire(up);
    respond("step_audio_volume", volumeReply(before, { index, count }));
    await fire(down);
    assert.equal(calls.at(-1).args.increase, false);
    assert.equal(calls.at(-1).args.displayed.index, index + 1);
  }
  assert.equal(calls.length, 10);
});

test("an in-flight slider and a step command cannot compete", async () => {
  const { slider, up, down } = volumeTrack("playback", 22);
  const response = Promise.withResolvers();
  respond("set_audio_volume", response.promise);
  const action = fire(slider, "change");
  await fire(up);
  assert.ok(down.disabled && up.disabled);
  response.resolve(volumeReply(22, { index: 3, count: 16 }));
  await action;
  assert.equal(calls.length, 1);
  assert.equal(up.disabled || down.disabled, false);
});

test("changed endpoint scale refreshes evidence and never retries a step", async (ctx) => {
  ctx.mock.method(console, "error", () => {});
  for (const reply of [() => { throw Error("audio_step:target_changed"); },
    volumeReply(40, { index: 5, count: 32 }), volumeReply(40, { index: 6, count: 16 })]) {
    const { up } = volumeTrack("playback", 25);
    respond("step_audio_volume", reply);
    respond("diagnose_audio", ready);
    await fire(up);
    assert.equal(notices.at(-1)[1], true);
  }
  assert.equal(calls.length, 6);
});

test("the same mute request cannot be submitted twice while a driver settles", async () => {
  const mute = control(".btn-audio-mute", { id: "mic", muted: "false" });
  const pending = Promise.withResolvers();
  respond("set_audio_mute", pending.promise);
  const first = fire(mute);
  await fire(mute);
  assert.equal(mute.disabled, true);
  assert.deepEqual(calls.map((c) => c.args), [{ deviceId: "mic", muted: true }]);
  respond("diagnose_audio", ready);
  pending.resolve();
  await first;
  assert.equal(mute.disabled, false);
});

test("exclusive mode changes lock both toggles until verification", async () => {
  const allow = control(".audio-exclusive-toggle", { id: "dac", kind: "playback" });
  const priority = control(".audio-exclusive-toggle", { id: "dac", kind: "playback" });
  allow.checked = true;
  priority.checked = true;
  const row = { querySelector: (selector) => selector.includes("allow") ? allow : priority };
  for (const toggle of [allow, priority]) {
    toggle.closest = (selector) => selector === ".audio-device-row" ? row
      : selector === ".audio-exclusive-toggle" ? toggle : null;
  }
  const pending = Promise.withResolvers();
  respond("set_audio_mode", pending.promise);
  const first = fire(priority, "change");
  await fire(allow, "change");
  assert.equal(allow.disabled && priority.disabled, true);
  assert.deepEqual(calls.map((c) => c.args.mode), ["exclusive_priority"]);
  respond("diagnose_audio", ready);
  pending.resolve();
  await first;
  assert.equal(allow.disabled || priority.disabled, false);
  allow.checked = false;
  respond("set_audio_mode");
  respond("diagnose_audio", ready);
  await fire(allow, "change");
  assert.equal(calls.at(-2).args.mode, "shared");
  assert.equal(priority.disabled, true);
  assert.equal(priority.checked, false);
});

test("a partial role switch leaves public settings available after a failed worker", async (ctx) => {
  ctx.mock.method(console, "error", () => {});
  for (const kind of ["playback", "capture"]) {
    const choose = control(".btn-audio-default", { kind, id: "dock" });
    respond("set_default_audio_device", () => { throw new Error("audio_default:worker_failed"); });
    respond("diagnose_audio", { ...split, one_click_available: false });
    await fire(choose);
    assert.equal(notices.at(-1)[1], true);
    assert.ok(audio.innerHTML.includes(t("toolkit.audio.roleMismatch")));
    assert.doesNotMatch(audio.innerHTML, /btn-audio-default/);
    assert.equal(element("btn-audio-settings").disabled, false);
    assert.deepEqual(calls.at(-2).args, { kind, deviceId: "dock" });
  }
});

const usb = element("usb-result");
const volume = (letter, access_state = "ready") => ({
  letter, volume_id: "vol-" + letter[0], access_state,
  format_snapshot: access_state === "ready" ? { serial: 0, disk_number: 7, owner: "USBSTOR\\DISK\\A" } : null,
  size_gb: 64, free_gb: 37, label: "Media", filesystem: "exFAT",
});
function enclosure(device_kind = "external_disk") {
  const volume_letters = ["E:", "F:", "G:", "H:"];
  return {
    complete: true, services: { services: [], issues: [] },
    drives: [{ ...volume("E:", "locked"), volume_id: null, unlock_volume_id: "unlock-E" },
      volume("F:", "unavailable"), volume("G:"), volume("H:")],
    devices: [{ name: "Dock", problem_code: 0, device_kind, volume_letters,
      slots: [{ volume_letters, access_state: "locked" }] }],
    bitlocker_error: "Access denied on F:",
  };
}
async function scanUsb(report, ...buttons) {
  usb.buttons = buttons;
  respond("diagnose_usb_progressive", report);
  await fire("btn-usb-scan");
}

for (const type of ["card_reader", "external_disk"]) {
  test(type + " keeps locked, unavailable and ready partitions separate", async () => {
    const unlock = control(".btn-usb-unlock", { letter: "E" });
    const wrong = control(".btn-usb-format", { letter: "E" });
    await scanUsb(enclosure(type), unlock, wrong);
    assert.ok(usb.innerHTML.includes(t("toolkit.usb.guide.lockedTitle")));
    assert.ok(usb.innerHTML.includes(t("toolkit.usb.bitlockerUnknown")));
    const letters = (action) => [...usb.innerHTML.matchAll(new RegExp('btn-usb-' + action + '" data-letter="([A-Z])"', 'g'))].map((m) => m[1]);
    assert.deepEqual(letters("unlock"), ["E"]);
    assert.deepEqual(letters("format"), ["G", "H"]);
    assert.deepEqual(letters("scan-lock"), ["G", "H"]);
    assert.equal(wrong.disabled, true);
    respond("usb_open_volume");
    await fire(unlock);
    assert.deepEqual(calls.at(-1).args, { driveLetter: "E:", expectedVolumeId: "unlock-E" });
  });
}

test("an absent or invalid format snapshot disables only the destructive control", async () => {
  for (const serial of [undefined, -1, 0x100000000, 0.5, "12", 0, 0xffffffff]) {
    const report = enclosure();
    report.drives[2].format_snapshot.serial = serial;
    const format = control(".btn-usb-format", { letter: "G" });
    const locks = control(".btn-usb-scan-lock", { letter: "G" });
    const eject = control(".btn-usb-eject", { letter: "G" });
    await scanUsb(report, format, locks, eject);
    assert.equal(format.disabled, serial !== 0 && serial !== 0xffffffff);
    assert.equal(locks.disabled || eject.disabled, false);
  }
});

async function withFormatDialog(run) {
  const fields = new Map();
  const field = (name) => {
    if (!fields.has(name)) fields.set(name, { ...control(), value: "", checked: false });
    return fields.get(name);
  };
  field("format-mode").value = "quick";
  field("filesystem").value = "exFAT";
  field("label").setCustomValidity = (error) => { field("label").error = error; };
  const form = field("form");
  form.elements = { namedItem: field };
  form.reportValidity = () => !field("label").error;
  const dialog = { ...control(), querySelector: field, showModal() {}, remove() {},
    close() { this.listeners.get("close")(); } };
  document.createElement = () => dialog;
  body.appendChild = () => {};
  try {
    const button = control(".btn-usb-format", { letter: "G", label: "Media", filesystem: "exFAT", size: "64.0" });
    const report = enclosure();
    await scanUsb(report, button);
    await fire(button);
    const submit = async () => {
      form.listeners.get("submit")({ preventDefault() {} });
      await settle();
    };
    await run({ button, report, field, submit });
  } finally {
    delete document.createElement;
    delete body.appendChild;
  }
}

for (const full of [false, true]) {
  test((full ? "full" : "quick") + " format requires valid confirmation and the displayed media identity", async () => {
    await withFormatDialog(async ({ field, report, submit }) => {
      field("format-mode").value = full ? "full" : "quick";
      await submit();
      field("backup-confirmed").checked = true;
      if (full) {
        field("letter-confirm").value = "H:";
        await submit();
        field("letter-confirm").value = "g:";
      }
      field("label").value = "A:B";
      await submit();
      assert.equal(calls.length, 1);
      field("label").value = "Backup";
      report.drives[2].format_snapshot.serial = 99;
      respond("usb_format_volume");
      respond("diagnose_usb", enclosure());
      await submit();
      assert.deepEqual(calls[1].args, {
        driveLetter: "G:", expectedVolumeId: "vol-G", filesystem: "exFAT", label: "Backup", full,
        snapshot: { serial: 0, disk_number: 7, owner: "USBSTOR\\DISK\\A" },
      });
    });
  });
}

test("a non-data partition is not presented as a permissions or retry problem", async (ctx) => {
  ctx.mock.method(console, "error", () => {});
  for (const reason of ["hidden_or_shadow_copy", "not_data_mbr_partition", "not_basic_data_partition", "conflicting_partition_types"]) {
    await withFormatDialog(async ({ field, submit }) => {
      field("backup-confirmed").checked = true;
      respond("usb_format_volume", () => { throw Error("usb_format:preflight_failed:" + reason); });
      await submit();
      assert.deepEqual(notices.at(-1), [t("toolkit.usb.partitionBlocked"), true]);
    });
  }
});

test("replacement during format confirmation cannot redirect the old dialog", async () => {
  await withFormatDialog(async ({ button, field, submit }) => {
    field("backup-confirmed").checked = true;
    const replacement = enclosure();
    replacement.drives[2].format_snapshot.serial = 123;
    await scanUsb(replacement, button);
    await submit();
    assert.deepEqual(calls.map((c) => c.name), ["diagnose_usb_progressive", "diagnose_usb_progressive"]);
  });
});

test("a late quick scan cannot replace the complete USB report", async () => {
  const early = { ...enclosure(), complete: false };
  const disabled = control(".btn-usb-format", { letter: "G" });
  await scanUsb(early, disabled);
  assert.equal(disabled.disabled, true);
  const final = enclosure();
  await scanUsb(({ requestId }) => {
    applyUsbProgress({ request_id: requestId, report: final });
    return early;
  });
  assert.doesNotMatch(usb.innerHTML, /data-usb-completion/);
  assert.ok(usb.innerHTML.includes(t("toolkit.usb.guide.lockedTitle")));
});

test("a readable disk can still have a Windows storage warning", async () => {
  const report = enclosure();
  report.drives = [volume("G:")];
  report.bitlocker_error = null;
  const device = report.devices[0];
  device.volume_letters = ["G:"];
  device.slots = [{ access_state: "mounted", volume_letters: ["G:"], storage_warning: "HealthStatus=1" }];
  await scanUsb(report);
  assert.match(usb.className, /result-warn/);
  assert.ok(usb.innerHTML.includes(t("toolkit.usb.storageWarning")));
  assert.match(usb.innerHTML, /exFAT/);
});

test("a changed mount invalidates the panel before any process can be closed", async (ctx) => {
  ctx.mock.method(console, "error", () => {});
  for (const error of ["usb_processes:target_changed", "usb_close:target_changed", null]) {
    const scan = control(".btn-usb-scan-lock", { letter: "G" });
    await scanUsb(enclosure(), scan);
    respond("usb_locking_processes", () => {
      if (error) throw new Error(error);
      return [{ pid: 20, name: "Editor", volume_id: "vol-H", drive_letter: "H", started_at: "123", can_close: true }];
    });
    await fire(scan);
    assert.doesNotMatch(usb.innerHTML, /btn-usb-format/);
    assert.doesNotMatch(element("usb-locks-G").innerHTML, /btn-usb-close-process/);
  }
});

test("a delayed process scan cannot replace an eject veto", async () => {
  const scan = control(".btn-usb-scan-lock", { letter: "G" });
  const eject = control(".btn-usb-eject", { letter: "G" });
  await scanUsb(enclosure(), scan, eject);
  const pending = Promise.withResolvers();
  respond("usb_locking_processes", pending.promise);
  const scanning = fire(scan);
  await settle();
  respond("usb_eject", { status: "busy", blocker_scan_failed: true, blockers: [] });
  await fire(eject);
  pending.resolve([{ name: "Old editor", volume_id: "vol-G", drive_letter: "G" }]);
  await scanning;
  assert.ok(element("usb-locks-G").innerHTML.includes(escapeHtml(t("toolkit.usb.usageCheckFailed"))));
  assert.doesNotMatch(element("usb-locks-G").innerHTML, /Old editor/);
});

test("a confirmed process retains the original volume and unrounded start time", async () => {
  const scan = control(".btn-usb-scan-lock", { letter: "G" });
  await scanUsb(enclosure(), scan);
  const started = "133834501234567890";
  respond("usb_locking_processes", [{ name: "Writer", pid: 1200, volume_id: "VOL-G", drive_letter: "G", started_at: started, can_close: true }]);
  await fire(scan);
  const list = element("usb-locks-G");
  assert.ok(list.innerHTML.includes('data-started-at="' + started + '"'));
  const close = control(".btn-usb-close-process", { letter: "G", volumeId: "VOL-G", startedAt: started, pid: "1200", process: "Writer" });
  close.closest = (selector) => selector === ".btn-usb-close-process" ? close : selector === "ul" ? list : null;
  respond("usb_close_process", { status: "requested" });
  respond("usb_locking_processes", []);
  await fire(close);
  assert.deepEqual(calls.at(-2).args, {
    driveLetter: "G:", expectedVolumeId: "VOL-G", expectedStartedAt: started, expectedProcessName: "Writer", pid: 1200,
  });
  assert.doesNotMatch(list.innerHTML, /btn-usb-close-process/);
});

test("a partial data removal stops the batch before the second LUN", async () => {
  for (const status of ["volume_ejected", "vetoed"]) {
    const batch = control(".btn-usb-eject-all", { letters: "G,H" });
    await scanUsb(enclosure("card_reader"), batch);
    respond("usb_eject", { status, data_removed: true });
    respond("diagnose_usb", { ...enclosure(), drives: [], devices: [] });
    await fire(batch);
    assert.equal(notices.at(-1)[1], true);
    assert.equal(calls.at(-2).args.expectedVolumeId, "vol-G");
  }
});

test("one successful disk removal covers its confirmed partitions only", async () => {
  const batch = control(".btn-usb-eject-all", { letters: "G,H,F" });
  await scanUsb(enclosure("card_reader"), batch);
  respond("usb_eject", { status: "ejected", ejected_volume_ids: ["VOL-G", "VOL-H"] });
  respond("usb_eject", { status: "ejected", ejected_volume_ids: ["vol-F"] });
  respond("diagnose_usb", { ...enclosure(), drives: [], devices: [], bitlocker_error: null });
  await fire(batch);
  assert.deepEqual(calls.filter((c) => c.name === "usb_eject").map((c) => c.args.expectedVolumeId), ["vol-G", "vol-F"]);
});

test("an eject acknowledgement for another volume cannot authorize removal", async (ctx) => {
  ctx.mock.method(console, "error", () => {});
  for (const button of [control(".btn-usb-eject", { letter: "G" }), control(".btn-usb-eject-all", { letters: "G,H" })]) {
    await scanUsb(enclosure("card_reader"), button);
    respond("usb_eject", { status: "ejected", ejected_volume_ids: ["vol-H"] });
    await fire(button);
    assert.equal(notices.at(-1)[1], true);
    assert.doesNotMatch(usb.innerHTML, /btn-usb-format/);
  }
});

test("an incomplete controller or partition map stops batch removal immediately", async (ctx) => {
  ctx.mock.method(console, "error", () => {});
  for (const reason of ["ambiguous_member", "ambiguous_volume", "partitions_changed", "incomplete_disk",
    "partitions_unavailable", "incomplete_member", "volume_identity_unavailable", "node_unavailable"]) {
    const batch = control(".btn-usb-eject-all", { letters: "G,H" });
    await scanUsb(enclosure("card_reader"), batch);
    respond("usb_eject", () => { throw Error("usb_eject:" + reason); });
    await fire(batch);
    assert.deepEqual(notices.at(-1), [t("toolkit.usb.scopeUnknown"), true]);
    assert.equal(calls.at(-1).args.expectedVolumeId, "vol-G");
    assert.doesNotMatch(usb.innerHTML, /btn-usb-eject/);
  }
});

test("an uncertain device operation invalidates stale buttons and stops the batch", async (ctx) => {
  ctx.mock.method(console, "error", () => {});
  for (const error of ["usb_eject:outcome_unknown", "usb_eject:target_changed", "usb_format:verification_failed:mismatch"]) {
    const batch = control(".btn-usb-eject-all", { letters: "G,H" });
    await scanUsb(enclosure("card_reader"), batch);
    respond("usb_eject", () => { throw Error(error); });
    await fire(batch);
    assert.match(usb.className, /result-warn/);
    assert.doesNotMatch(usb.innerHTML, /btn-usb-format/);
    assert.equal(notices.at(-1)[1], true);
  }
});

const bt = element("bluetooth-result");
const radio = (connected, battery_state, battery_percent = 53) => ({
  timestamp: "2026-01-01T00:00:00Z", healthy: true, adapter_count: 1, bthserv_state: "Running",
  issues: [], devices: [{ name: "Stylus", instance_id: "device", status: "OK", connected, battery_state, battery_percent }],
});

test("Bluetooth connection and battery require independent live evidence", () => {
  const battery = t("toolkit.bluetooth.battery", { percent: 53 });
  for (const evidence of [radio(null, "unavailable"), radio(false, "live"), radio(true, "unavailable")]) {
    renderBluetoothReport(evidence);
    assert.ok(!bt.innerHTML.includes(battery));
  }
  renderBluetoothReport(radio(true, "live", 255));
  assert.ok(!bt.innerHTML.includes(t("toolkit.bluetooth.battery", { percent: 100 })));
  renderBluetoothReport({ ...radio(true, "live"), instance_actions: true });
  assert.ok(bt.innerHTML.includes(battery));
  assert.match(bt.innerHTML, /btn-bt-reconnect/);
});

test("an older Windows host offers Bluetooth settings and refreshes on return", async () => {
  renderBluetoothReport({ ...radio(false, "unavailable"), instance_actions: false });
  assert.match(bt.innerHTML, /btn-bt-settings/);
  assert.doesNotMatch(bt.innerHTML, /btn-bt-reconnect|btn-bt-remove/);
  respond("open_bluetooth_settings");
  await fire(control(".btn-bt-settings"));
  respond("check_bluetooth", radio(true, "live"));
  window.listeners.get("focus")();
  await settle();
  assert.ok(bt.innerHTML.includes(t("toolkit.bluetooth.battery", { percent: 53 })));
});

test("a newer Bluetooth scan wins even if the older request completes last", async () => {
  const earlier = Promise.withResolvers();
  respond("check_bluetooth", earlier.promise);
  const first = fire("btn-bluetooth-scan");
  respond("check_bluetooth", radio(false, "unavailable"));
  await fire("btn-bluetooth-scan");
  earlier.resolve(radio(true, "live"));
  await first;
  assert.ok(bt.innerHTML.includes(t("toolkit.bluetooth.disconnected")));
});

test("a pending GATT reply cannot revive a disconnected peripheral", async () => {
  const live = Promise.withResolvers();
  respond("check_bluetooth_live", live.promise);
  renderBluetoothReport(radio(null, "refreshing"));
  renderBluetoothReport(radio(false, "unavailable"));
  live.resolve(radio(true, "live"));
  await settle();
  assert.ok(!bt.innerHTML.includes(t("toolkit.bluetooth.battery", { percent: 53 })));
});

test("shared gateway addresses retain the evidence of the correct adapter", () => {
  const gateway = "192.168.1.1";
  const adapters = ["Ethernet", "Wireless"].map((name) => ({ name, id: name, gateways: [gateway], oper_status: "up" }));
  renderNetworkReport({ adapters, network_connected: true, internet_reachable: true, services,
    gateway_checks: [{ adapter_id: "Wireless", gateway, reachable: false },
      { adapter_id: "Ethernet", gateway, reachable: true }] });
  const html = element("network-result").innerHTML;
  const first = html.indexOf(gateway + " · " + t("toolkit.network.evidence.icmpReply"));
  const second = html.indexOf(gateway + " · " + t("toolkit.network.evidence.icmpNoReply"));
  assert.ok(first >= 0 && second > first);
});

test("late device scans cannot replace newer diagnostics or their warnings", async () => {
  for (const outcome of ["resolve", "reject"]) {
    const earlier = Promise.withResolvers();
    respond("diagnose_devices", earlier.promise);
    const first = fire("btn-devices-scan");
    respond("diagnose_devices", { classes: [], problems: [], unknown_status_count: 2 });
    await fire("btn-devices-scan");
    earlier[outcome](outcome === "resolve" ? { classes: [], problems: [] } : new Error("offline"));
    await first;
    assert.match(element("devices-result").className, /result-warn/);
  }
});

test("driver confirmation expires if the row changes during the dialog or INF selection", async () => {
  const form = control();
  const dialog = { ...control(), querySelector: () => form, showModal() {}, close() {} };
  document.createElement = () => dialog;
  body.appendChild = () => {};
  try {
    for (const stage of ["confirm", "select", "valid"]) {
      const row = control(".toolkit-device-row", { deviceId: "original" });
      const button = control(".btn-device-driver-action", { action: "install_inf" });
      button.closest = (selector) => selector === ".toolkit-device-row" ? row : button;
      const pending = element("devices-result").listeners.get("click")({ target: button });
      if (stage === "confirm") button.isConnected = false;
      else respond("plugin:dialog|open", () => {
        if (stage === "select") row.dataset.deviceId = "replacement";
        return "driver.inf";
      });
      if (stage === "valid") respond("repair_device_driver", { verified: false });
      form.listeners.get("submit")({ preventDefault() {} });
      await pending;
    }
    const repairs = calls.filter((call) => call.name === "repair_device_driver");
    assert.deepEqual(repairs.map((call) => call.args), [
      { deviceId: "original", actionId: "install_inf", infPath: "driver.inf" },
    ]);
  } finally {
    delete document.createElement;
    delete body.appendChild;
  }
});

test("an incomplete driver inventory is not a clean bill of health", () => {
  renderDevicesReport({ classes: [], problems: [], unknown_status_count: 2 });
  assert.match(element("devices-result").className, /result-warn/);
});

test("reserved-range uncertainty disables both individual and bulk port release", () => {
  const scan = { scan_id: "s", releasable_count: 1, entries: [
    { pid: 400, process_name: "editor", port: 8080, category: "unknown", message_id: "releasable", can_terminate: true },
  ] };
  renderPortScan(scan);
  assert.match(element("port-list").innerHTML, /btn-port-release/);
  for (const partial of [{ excluded_error: "denied" }, { scan_id: "" }]) {
    renderPortScan({ ...scan, ...partial });
    assert.doesNotMatch(element("port-list").innerHTML, /btn-port-release/);
    assert.equal(element("btn-release-all-ports").disabled, true);
  }
});
