import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-dialog";
import { t, formatDuration, formatTime } from "./i18n.js";
import { enhanceSelectMenus } from "./select-menu.js";

const $ = (id) => document.getElementById(id);

export function escapeHtml(s) {
  return String(s)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

function isGenericHardwareName(name) {
  return /^(?:USB Composite Device|USB Mass Storage Device|USB Storage Device|USB device|Unknown USB Device|Unknown device|Generic(?:-\w+)?(?: USB)? Device|Disk drive|UAS Mass Storage Device)$/i.test(String(name ?? "").trim());
}

function setPanel(el, state, html) {
  el.className = `result-panel result-${state}`;
  el.innerHTML = html;
}

function renderList(items, emptyText) {
  if (!items?.length) {
    return `<p class="result-muted">${escapeHtml(emptyText)}</p>`;
  }
  return `<ul class="result-list">${items.map((i) => `<li>${escapeHtml(i)}</li>`).join("")}</ul>`;
}

function formatServiceLabel(labelId) {
  const key = `toolkit.services.label.${labelId}`;
  const text = t(key);
  return text !== key ? text : labelId;
}

function formatServiceIssue(issue) {
  const label = formatServiceLabel(issue.label_id);
  const key = `toolkit.services.issue.${issue.id}`;
  const text = t(key, {
    name: label,
    service: issue.service_name ?? "—",
    state: issue.state ?? "—",
  });
  return text !== key ? text : issue.id;
}

function formatServiceState(service) {
  if (!service) return t("toolkit.unknown");
  if (typeof service === "string") {
    if (service === "Running") return t("toolkit.ok");
    return service ? t("toolkit.warn") : t("toolkit.unknown");
  }
  if (service.expected_stopped) return t("toolkit.services.onDemand");
  if (service.state === "Running") return t("toolkit.ok");
  if (service.state) return t("toolkit.warn");
  return t("toolkit.unknown");
}

function rawErrorText(error) {
  if (error instanceof Error && error.message) return error.message;
  return String(error ?? "").trim() || "Unknown error";
}

const uncertainUsbScope = /usb_eject:(ambiguous_member|ambiguous_volume|partitions_changed|partitions_unavailable|incomplete_disk|incomplete_member|volume_identity_unavailable|node_unavailable)/i;

function userErrorMessage(error, fallbackKey = "errors.operationFailed") {
  const raw = rawErrorText(error).toLowerCase();
  if (raw.startsWith("audio_default:") || raw.includes("audio default change timed out")) {
    return t("toolkit.audio.switchUnconfirmed");
  }
  if (raw.includes("usb:busy")) return t("toolkit.usb.operationBusy");
  if (uncertainUsbScope.test(raw)) return t("toolkit.usb.scopeUnknown");
  if (/usb_format:preflight_failed:(hidden_or_shadow_copy|conflicting_partition_types|not_basic_data_partition|not_data_mbr_partition)/.test(raw)) {
    return t("toolkit.usb.partitionBlocked");
  }
  if (/usb_(format|eject):outcome_unknown|usb_format:verification_/.test(raw)) return t("toolkit.usb.outcomeUnknown");
  if (raw.includes("usb_format:volume_not_found:unreadable")) return t("toolkit.usb.access.unavailableHint");
  if (/usb_(open|eject|processes):target_changed|usb_format:volume_not_found/.test(raw)) return t("toolkit.usb.formatVolumeMissing");
  if (/usb_close:(target_changed|process_query_empty|not_related_to_volume)/.test(raw)) return t("toolkit.usb.usageCheckFailed");
  if (raw.includes("service_repair_busy")) return t("errors.serviceRepairBusy");
  if (
    raw.includes("admin_required") ||
    raw.includes("usb_format:access_denied") ||
    raw.includes("permissiondenied") ||
    raw.includes("access is denied") ||
    raw.includes("access denied") ||
    raw.includes("requested registry access is not allowed") ||
    raw.includes("securityexception")
  ) {
    return t("errors.permissionDenied");
  }
  if (raw.includes("timeout") || raw.includes("timed out") || raw.includes("超时")) {
    return t("errors.timeout");
  }
  return t(fallbackKey);
}

function renderOperationError(error, context, fallbackKey = "errors.detectionFailed", friendlyOverride = "") {
  const friendly = friendlyOverride || userErrorMessage(error, fallbackKey);
  return `<p class="result-msg warn">${escapeHtml(friendly)}</p>
    <details class="technical-details advanced-only">
      <summary>${escapeHtml(t("toolkit.technicalDetails"))}</summary>
      <div class="result-section">
        <div class="result-section-title">${escapeHtml(t("errors.technicalContext", { context }))}</div>
        <pre class="technical-error mono">${escapeHtml(rawErrorText(error))}</pre>
      </div>
    </details>`;
}

function notifyOperationError(showToast, error, context, fallbackKey = "errors.operationFailed") {
  const friendly = userErrorMessage(error, fallbackKey);
  const raw = rawErrorText(error);
  const message = document.documentElement.classList.contains("show-advanced")
    ? `${friendly} ${t("errors.technicalContext", { context })} · ${t("errors.rawDetail")}: ${raw.slice(0, 280)}`
    : friendly;
  console.error(`[ZeroTick:${context}]`, error);
  showToast(message, true);
}

async function runButtonTask(button, task) {
  if (!button || button.disabled) return;
  button.disabled = true;
  button.setAttribute("aria-busy", "true");
  await new Promise((resolve) => requestAnimationFrame(() => resolve()));
  try {
    await task();
  } finally {
    if (button.isConnected) {
      button.disabled = false;
      button.removeAttribute("aria-busy");
    }
  }
}

function renderServicesBlock(services, titleKey, queryFailed = false) {
  const rows = (services?.services ?? [])
    .map((svc) => {
      const badge = svc.state === "Running" || svc.expected_stopped ? "ok" : svc.state ? "crit" : "warn";
      return `<div class="result-row">
        <span class="result-label">${escapeHtml(formatServiceLabel(svc.label_id))}</span>
        <span class="result-value"><span class="result-badge result-badge-${badge}">${escapeHtml(formatServiceState(svc))}</span></span>
      </div>`;
    })
    .join("");
  const issues = renderList(
    (services?.issues ?? []).map(formatServiceIssue),
    t(queryFailed ? "toolkit.unknown" : "toolkit.services.noIssues"),
  );
  return `<details class="technical-details advanced-only">
    <summary>${escapeHtml(t("toolkit.technicalDetails"))}</summary>
    <div class="result-section">
      <div class="result-section-title">${escapeHtml(t(titleKey))}</div>
      ${rows || `<p class="result-muted">${escapeHtml(t("toolkit.empty"))}</p>`}
    </div>
    <div class="result-section">
      <div class="result-section-title">${escapeHtml(t("toolkit.services.issues"))}</div>
      ${issues}
    </div></details>`;
}

function renderGuidance(level, titleKey, summaryKey, actionKeys = []) {
  const actions = actionKeys
    .map((key) => `<li>${escapeHtml(t(key))}</li>`)
    .join("");
  return `<section class="diagnosis-guide diagnosis-guide-${level}">
    <div class="diagnosis-guide-copy">
      <div class="diagnosis-guide-kicker">${escapeHtml(t(`toolkit.verdict.${level}`))}</div>
      <h3>${escapeHtml(t(titleKey))}</h3>
      <p>${escapeHtml(t(summaryKey))}</p>
    </div>
    ${actions ? `<div class="diagnosis-actions"><span>${escapeHtml(t("toolkit.recommendedActions"))}</span><ol>${actions}</ol></div>` : ""}
  </section>`;
}

function renderRepairBlock(result, remainingIssue = false) {
  if (!result) return "";
  const changed = (result.services_restarted?.length ?? 0) > 0;
  const restarted = changed ? renderList(result.services_restarted, "") : "";
  const errors = result.service_errors?.length ? renderList(result.service_errors, "") : "";
  const needsAttention = Boolean(errors || remainingIssue);
  const verdictKey = needsAttention
    ? "toolkit.repairResult.needsAttention"
    : changed
      ? "toolkit.repairResult.rechecked"
      : "toolkit.repairResult.noneRestarted";
  return `
    ${result.needs_admin ? `<p class="info-banner">${escapeHtml(t("toolkit.repairResult.adminBanner"))}</p>` : ""}
    <p class="repair-verdict ${needsAttention ? "warn" : "ok"}">${escapeHtml(t(verdictKey))}</p>
    ${changed ? `<div class="result-section">
      <div class="result-section-title">${escapeHtml(t("toolkit.repairResult.restarted"))}</div>
      ${restarted}
    </div>` : ""}
    ${errors ? `<div class="result-section advanced-only"><div class="result-section-title">${escapeHtml(t("toolkit.repairResult.failed"))}</div>${errors}</div>` : ""}`;
}

function showRepairOutcome(showToast, result, remainingIssue) {
  const hasErrors = (result.service_errors?.length ?? 0) > 0;
  const changed = (result.services_restarted?.length ?? 0) > 0;
  const failed = hasErrors || remainingIssue;
  const key = failed
    ? "toolkit.repairResult.needsAttention"
    : changed
      ? "toolkit.repairResult.rechecked"
      : "toolkit.repairResult.noneRestarted";
  showToast(t(key), failed);
}

function renderVpnBlock(vpn, incomplete = false) {
  const active = Boolean(vpn?.active);
  const hasCandidates = Boolean(vpn?.adapters?.length);
  const uncertainTunnel = incomplete || (hasCandidates && !vpn.connections?.length);
  const statusText = vpn?.connections?.length
    ? t("toolkit.network.vpnActive")
    : vpn?.proxy?.active
      ? t("toolkit.network.proxyActive")
      : t(vpn && !uncertainTunnel ? "toolkit.network.vpnInactive" : "toolkit.unknown");
  const badge = vpn && !uncertainTunnel ? "ok" : "warn";
  const connItems = (vpn?.connections ?? []).map(
    (c) => `${c.name}${c.server ? ` → ${c.server}` : ""}`,
  );
  const adapterItems = (vpn?.adapters ?? []).map((a) => `${a.name} — ${a.description}`);
  const proxyMode = vpn?.proxy?.active
    ? t(`toolkit.network.proxyMode.${vpn.proxy.mode || "combined"}`)
    : "";
  const proxySources = (vpn?.proxy?.sources ?? []).map((source) =>
    `${t(`toolkit.network.proxySource.${source.kind || "manual"}`)} · ${source.address}`,
  );
  const proxyProviders = (vpn?.proxy?.providers ?? []).map((provider) => {
    const evidence = t(`toolkit.network.proxyEvidence.${provider.evidence || "related_process"}`);
    const technical = [provider.pid ? `PID ${provider.pid}` : "", provider.path || ""].filter(Boolean).join(" · ");
    return `${escapeHtml(provider.name)} · ${escapeHtml(evidence)}${technical ? ` <span class="advanced-only advanced-inline mono">· ${escapeHtml(technical)}</span>` : ""}`;
  });
  const providerBlock = vpn?.proxy?.active
    ? proxyProviders.length
      ? `<div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.proxyProvider"))}</span><span class="result-value"><ul class="result-list">${proxyProviders.map((item) => `<li>${item}</li>`).join("")}</ul></span></div>`
      : `<div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.proxyProvider"))}</span><span class="result-value result-muted">${escapeHtml(t("toolkit.network.proxyProviderUnknown"))}</span></div>`
    : "";
  const hint = active || hasCandidates
    ? `<p class="result-muted">${escapeHtml(t("toolkit.network.vpnActiveHint"))}</p>`
    : "";
  return `
    <div class="result-section">
      <div class="result-section-title">${escapeHtml(t("toolkit.network.vpnTitle"))}</div>
      <div class="result-row">
        <span class="result-label">${escapeHtml(t("toolkit.network.vpnStatus"))}</span>
        <span class="result-value"><span class="result-badge result-badge-${badge}">${escapeHtml(statusText)}</span></span>
      </div>
      ${hint}
      ${proxyMode ? `<div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.proxy"))}</span><span class="result-value">${escapeHtml(proxyMode)}</span></div>` : ""}
      ${proxySources.length ? `<div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.proxyAddress"))}</span><span class="result-value">${renderList(proxySources, "")}</span></div>` : ""}
      ${providerBlock}
      ${
        connItems.length
          ? `<div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.vpnConnections"))}</span><span class="result-value">${renderList(connItems, "")}</span></div>`
          : ""
      }
      ${
        adapterItems.length
          ? `<div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.vpnAdapters"))}</span><span class="result-value">${renderList(adapterItems, "")}</span></div>`
          : ""
      }
    </div>`;
}

function formatSpeedTestError(error) {
  const raw = String(error);
  if (!raw.startsWith("speed_test:")) return userErrorMessage(error, "toolkit.network.speedError.unknown");
  const code = raw.slice("speed_test:".length);
  const key = `toolkit.network.speedError.${code}`;
  const message = t(key);
  return message === key ? t("toolkit.network.speedError.unknown") : message;
}

function formatAudioModeError(error) {
  const raw = String(error);
  if (raw.includes("audio_mode:admin_required")) {
    return t("toolkit.audio.modeAdminRequired");
  }
  if (raw.includes("audio_mode:access_denied")) {
    return t("toolkit.audio.modeAccessDenied");
  }
  if (raw.includes("audio_mode:endpoint_not_found")) {
    return t("toolkit.audio.modeEndpointMissing");
  }
  if (raw.includes("audio_mode:verify_failed")) {
    return t("toolkit.audio.modeVerifyFailed");
  }
  if (raw.includes("audio_mode:property_store_unavailable") || raw.includes("audio_mode:interface_unavailable")) {
    return t("toolkit.audio.modeInterfaceUnavailable");
  }
  if (raw.includes("audio_mode:write_failed")) {
    return t("toolkit.audio.modeChangeFailed");
  }
  return userErrorMessage(error);
}

export function renderNetworkSpeedResult(result) {
  const el = $("network-result");
  const mbps = Number(result.speed_mbps ?? 0).toFixed(2);
  const kb = ((result.bytes ?? 0) / 1024).toFixed(1);
  const vpnNote = result.vpn_active
    ? `<p class="result-muted">${escapeHtml(t("toolkit.network.vpnActiveHint"))}</p>`
    : "";
  setPanel(
    el,
    "ok",
    `
    <div class="result-head">
      <span class="result-badge result-badge-ok">${escapeHtml(t("toolkit.network.speedDone"))}</span>
      <span class="result-time">${formatTime(new Date().toISOString())}</span>
    </div>
    <div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.speedMbps"))}</span><span class="result-value mono">${escapeHtml(mbps)} Mbps</span></div>
    <div class="result-row advanced-only"><span class="result-label">${escapeHtml(t("toolkit.network.speedBytes"))}</span><span class="result-value mono">${escapeHtml(kb)} KB</span></div>
    <div class="result-row advanced-only"><span class="result-label">${escapeHtml(t("toolkit.network.speedDuration"))}</span><span class="result-value mono">${escapeHtml(formatDuration(result.duration_ms))}</span></div>
    ${vpnNote}
  `,
  );
}

function networkDiagnosisKeys(report) {
  const reasons = [];
  if (networkAdapterCount(report) === 0) reasons.push("toolkit.network.diagnosis.noAdapter");
  if (report.network_connected === false) reasons.push("toolkit.network.diagnosis.linkDisconnected");
  if (report.internet_reachable === false) reasons.push("toolkit.network.evidence.internetUnavailable");
  if (report.internet_reachable === false && report.vpn?.active) {
    reasons.push("toolkit.network.diagnosis.vpnOrProxy");
  }
  if (report.services?.issues?.length) {
    reasons.push("toolkit.network.diagnosis.serviceIssue");
  }
  if (report.network_connected == null || report.internet_reachable == null
    || !report.services || report.adapter_error || report.service_error || report.vpn_error || !report.vpn) {
    reasons.push("toolkit.network.diagnosis.statusUnknown");
  }
  return reasons.length ? reasons : ["toolkit.network.diagnosis.snapshotHealthy"];
}

function networkAdapterCount(report) {
  return report.adapter_error ? null
    : report.adapter_present_count
      ?? report.adapters?.filter((adapter) => adapter.oper_status !== "not_present").length
      ?? report.adapter_count ?? null;
}

function renderNetworkAdapters(report) {
  const adapters = report.adapters ?? [];
  const kinds = new Set(["ethernet", "wifi", "tunnel", "other"]);
  const statuses = new Set(["up", "down", "dormant", "not_present", "lower_layer_down", "testing", "unknown"]);
  const rows = adapters.map((adapter) => {
    const kind = kinds.has(adapter.kind) ? adapter.kind : "other";
    const status = statuses.has(adapter.oper_status) ? adapter.oper_status : "unknown";
    const row = (key, values, advanced = false) => `<div class="result-row${advanced ? " advanced-only" : ""}"><span class="result-label">${escapeHtml(t(`toolkit.network.evidence.${key}`))}</span><span class="result-value">${escapeHtml(values?.length ? values.join(" · ") : t("toolkit.network.evidence.noneReported"))}</span></div>`;
    const gateways = (adapter.gateways ?? []).map((gateway) => {
      const check = adapter.id && (report.gateway_checks ?? []).find((item) => item.adapter_id === adapter.id && item.gateway === gateway);
      const state = check?.reachable === true ? "icmpReply" : check?.reachable === false ? "icmpNoReply" : "icmpUnknown";
      return `${gateway} · ${t(`toolkit.network.evidence.${state}`)}`;
    });
    return `<section class="result-section">
      <div class="result-section-title">${escapeHtml(adapter.name)}</div>
      <p>${escapeHtml(t(`toolkit.network.evidence.kind.${kind}`))} · ${escapeHtml(t(`toolkit.network.evidence.status.${status}`))}</p>
      ${adapter.has_apipa ? `<p class="result-msg warn">${escapeHtml(t("toolkit.network.evidence.apipa"))}</p>` : ""}
      ${row("ipv4", adapter.ipv4_addresses)}
      ${row("gateways", gateways)}
      ${row("dns", adapter.dns_servers)}
      ${row("ipv6", adapter.ipv6_addresses, (adapter.ipv4_addresses?.length ?? 0) > 0)}
      ${row("assignment", [t(adapter.dhcp_enabled === true ? "toolkit.network.evidence.automatic" : adapter.dhcp_enabled === false ? "toolkit.network.evidence.manual" : "toolkit.unknown")], true)}
      <div class="result-muted mono advanced-only">${escapeHtml(adapter.description)} · ${escapeHtml(adapter.id)} · ${escapeHtml(adapter.if_index)}</div>
    </section>`;
  }).join("");
  return `<div class="result-section"><div class="result-section-title">${escapeHtml(t("toolkit.network.evidence.adaptersTitle"))}</div>
    ${rows || `<p class="result-muted">${escapeHtml(t(report.adapter_error ? "toolkit.network.evidence.adaptersFailed" : "toolkit.network.evidence.noAdapters"))}</p>`}
    ${adapters.some((adapter) => adapter.gateways?.length) ? `<p class="result-muted">${escapeHtml(t("toolkit.network.evidence.icmpScope"))}</p>` : ""}
  </div>`;
}

export function renderNetworkReport(report) {
  const el = $("network-result");
  const healthy = Boolean(report.services && !report.service_error && !report.services.issues?.length);
  const connected = report.network_connected;
  const internet = report.internet_reachable;

  let guide = renderGuidance("ok", "toolkit.network.guide.okTitle", "toolkit.network.guide.okSummary");
  let state = "ok";
  if (networkAdapterCount(report) === 0) {
    state = "crit";
    guide = renderGuidance("crit", "toolkit.network.guide.noAdapterTitle", "toolkit.network.guide.noAdapterSummary", ["toolkit.network.guide.noAdapterStep1", "toolkit.network.guide.noAdapterStep2", "toolkit.network.guide.noAdapterStep3"]);
  } else if (connected === false) {
    state = "crit";
    guide = renderGuidance("crit", "toolkit.network.guide.disconnectedTitle", "toolkit.network.guide.disconnectedSummary", ["toolkit.network.guide.disconnectedStep1", "toolkit.network.guide.disconnectedStep2"]);
  } else if (internet === false) {
    state = "warn";
    guide = renderGuidance("warn", "toolkit.network.guide.noInternetTitle", "toolkit.network.guide.noInternetSummary", ["toolkit.network.guide.noInternetStep1", "toolkit.network.guide.noInternetStep2", "toolkit.network.guide.noInternetStep3"]);
  } else if (connected == null || internet == null || !report.services || report.adapter_error || report.service_error || report.vpn_error || !report.vpn) {
    state = "warn";
    guide = renderGuidance("warn", "toolkit.network.guide.connectivityUnknownTitle", "toolkit.network.guide.connectivityUnknownSummary", ["toolkit.network.guide.connectivityUnknownStep1"]);
  } else if (!healthy) {
    state = "warn";
    guide = renderGuidance("warn", "toolkit.network.guide.serviceTitle", "toolkit.network.guide.serviceSummary", ["toolkit.network.guide.serviceStep1", "toolkit.network.guide.serviceStep2"]);
  }

  setPanel(
    el,
    state,
    `
    ${guide}
    <div class="result-head">
      <span class="result-badge result-badge-${state}">${escapeHtml(t(`toolkit.verdict.${state}`))}</span>
      <span class="result-time">${formatTime(new Date().toISOString())}</span>
    </div>
    <div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.evidence.windowsInternet"))}</span><span class="result-value">${escapeHtml(internet === true ? t("toolkit.network.available") : internet === false ? t("toolkit.network.unavailable") : t("toolkit.unknown"))}</span></div>
    <div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.networkConnection"))}</span><span class="result-value">${escapeHtml(connected === true ? t("toolkit.network.connected") : connected === false ? t("toolkit.network.disconnected") : t("toolkit.unknown"))}</span></div>
    <div class="result-row network-diagnosis-summary">
      <span class="result-label">${escapeHtml(t("toolkit.network.diagnosisTitle"))}</span>
      <span class="result-value"><ul class="result-list">${networkDiagnosisKeys(report).map((key) => `<li>${escapeHtml(t(key))}</li>`).join("")}</ul></span>
    </div>
    <div class="result-row advanced-only"><span class="result-label">${escapeHtml(t("toolkit.network.adapters"))}</span><span class="result-value">${escapeHtml(report.adapter_error ? t("toolkit.unknown") : String(report.adapter_count ?? t("toolkit.unknown")))}</span></div>
    <div class="result-row advanced-only"><span class="result-label">${escapeHtml(t("toolkit.network.adaptersPresent"))}</span><span class="result-value">${escapeHtml(String(networkAdapterCount(report) ?? t("toolkit.unknown")))}</span></div>
    ${renderNetworkAdapters(report)}
    ${report.adapter_error ? renderOperationError(report.adapter_error, "network_adapters", "toolkit.network.evidence.adaptersFailed") : ""}
    ${renderVpnBlock(report.vpn, Boolean(report.vpn_error))}
    ${report.vpn_error ? renderOperationError(report.vpn_error, "network_vpn", "toolkit.network.evidence.vpnFailed") : ""}
    ${report.service_error ? renderOperationError(report.service_error, "network_services", "toolkit.network.evidence.servicesFailed") : ""}
    ${renderServicesBlock(report.services, "toolkit.network.servicesTitle", Boolean(report.service_error))}
  `,
  );
}

function networkTarget() {
  try {
    const url = new URL($("network-target").value.trim());
    if (!["https:", "http:"].includes(url.protocol) || url.username || url.password) throw new Error();
    return url.href;
  } catch {
    throw new Error("network_probe:invalid_target");
  }
}

function networkActionErrorMessage(error) {
  return rawErrorText(error).includes("invalid_target")
    ? t("toolkit.network.target.invalid") : userErrorMessage(error);
}

function renderConnectionProbe(probe, titleKey) {
  if (!probe) return "";
  const dnsStatuses = new Set(["resolved", "failed", "timeout", "busy", "not_required"]);
  const dns = dnsStatuses.has(probe.dns_status) ? probe.dns_status : "unknown";
  const responded = Number.isInteger(probe.http_status) && probe.http_status >= 100 && probe.http_status <= 599;
  const errors = new Set(["timeout", "tls", "connect", "response", "dns_unavailable"]);
  const error = errors.has(probe.http_error) ? probe.http_error : "unknown";
  const httpMessage = responded ? t("toolkit.network.target.responded")
    : ["resolved", "not_required"].includes(dns) ? t(`toolkit.network.target.httpError.${error}`)
      : t("toolkit.network.target.httpSkipped");
  return `<div class="result-section">
    <div class="result-section-title">${escapeHtml(t(titleKey))}</div>
    <p>${escapeHtml(probe.target)}</p>
    <div class="result-row"><span class="result-label">${escapeHtml(t("toolkit.network.target.dnsLabel"))}</span><span class="result-value">${escapeHtml(t(`toolkit.network.target.dns.${dns}`))}</span></div>
    <p class="result-msg ${responded ? "ok" : "warn"}">${escapeHtml(httpMessage)}</p>
    ${responded && probe.http_status >= 400 ? `<p class="result-muted">${escapeHtml(t("toolkit.network.target.serverIssue"))}</p>` : ""}
    <div class="result-muted advanced-only">${escapeHtml(t("toolkit.network.target.addresses"))}: ${escapeHtml((probe.addresses ?? []).join(" · ") || t("toolkit.network.evidence.noneReported"))}</div>
    ${responded ? `<div class="result-muted advanced-only">${escapeHtml(t("toolkit.network.target.httpStatus", { status: probe.http_status }))}</div>` : ""}
    <p class="result-muted">${escapeHtml(t("toolkit.network.target.duration", { duration: formatDuration(probe.elapsed_ms) }))}</p>
  </div>`;
}

function networkRepairOutcome(result) {
  return ["target_recovered", "target_responded", "needs_attention", "unverified"].includes(result.outcome)
    ? result.outcome : "unverified";
}

function networkRepairWarning(result) {
  return !["target_recovered", "target_responded"].includes(networkRepairOutcome(result))
    || result.needs_admin || result.service_errors?.length || result.refresh_error || result.verification_error
    || result.after?.adapter_error || result.after?.service_error || result.after?.vpn_error
    || result.after?.services?.issues?.length;
}

function renderNetworkRepairResult(result, flushOnly) {
  const outcome = networkRepairOutcome(result);
  const labels = { Dnscache: "dns", Dhcp: "dhcp", NlaSvc: "network" };
  const completed = (result.services_restarted ?? []).map((name) => labels[name]
    ? formatServiceLabel(labels[name]) : t("toolkit.network.target.networkService"));
  const errorBlock = (error, label, context) => error
    ? `<div class="result-section"><div class="result-section-title">${escapeHtml(t(`toolkit.network.target.${label}`))}</div>${renderOperationError(error, context)}</div>` : "";
  return `<section class="network-action-result" aria-live="polite">
    <h3 class="repair-verdict ${networkRepairWarning(result) ? "warn" : "ok"}">${escapeHtml(t(`toolkit.network.target.outcome.${outcome}`))}</h3>
    <p>${escapeHtml(t(`toolkit.network.target.summary.${outcome}`))}</p>
    <p class="result-muted">${escapeHtml(t("toolkit.network.target.scope"))}</p>
    ${result.needs_admin ? `<p class="info-banner">${escapeHtml(t("toolkit.repairResult.adminBanner"))}</p>` : ""}
    ${!flushOnly ? `<div class="result-section"><div class="result-section-title">${escapeHtml(t("toolkit.network.target.servicesDone"))}</div>${renderList(completed, t("toolkit.network.target.noServicesDone"))}</div>` : ""}
    <p>${escapeHtml(t(result.dns_cache_cleared ? "toolkit.network.target.dnsCleared" : result.dns_flush_attempted ? "toolkit.network.target.dnsNotCleared" : "toolkit.network.target.dnsNotAttempted"))}</p>
    ${result.service_errors?.length ? `<div class="result-section"><div class="result-section-title">${escapeHtml(t("toolkit.network.target.operationErrors"))}</div>${result.service_errors.map((error) => renderOperationError(error, "network_repair", "toolkit.network.target.operationFailed")).join("")}</div>` : ""}
    ${renderConnectionProbe(result.before_test, "toolkit.network.target.before")}
    ${errorBlock(result.before_error, "beforeFailed", "network_before_test")}
    ${renderConnectionProbe(result.after_test, "toolkit.network.target.after")}
    ${errorBlock(result.verification_error, "verificationFailed", "network_after_test")}
    ${errorBlock(result.refresh_error, "refreshFailed", "network_refresh")}
    ${!result.after ? `<p class="result-msg warn">${escapeHtml(t("toolkit.network.target.previousSnapshot"))}</p>` : ""}
  </section>`;
}

function clearNetworkConclusion() {
  const el = $("network-result");
  el.querySelectorAll(":scope > .network-action-result, :scope > .diagnosis-guide, :scope > .network-diagnosis-summary, :scope > .result-head, :scope > .result-empty").forEach((node) => node.remove());
  return el;
}

function showNetworkActionError(error, context, showToast) {
  const el = clearNetworkConclusion();
  el.className = "result-panel result-warn";
  el.insertAdjacentHTML("afterbegin", `<section class="network-action-result">${renderOperationError(error, context, "errors.operationFailed", networkActionErrorMessage(error))}<p class="result-muted">${escapeHtml(t("toolkit.network.target.previousSnapshot"))}</p></section>`);
  showToast(networkActionErrorMessage(error), true);
}

function showNetworkPending(messageKey) {
  const el = clearNetworkConclusion();
  el.className = "result-panel result-loading";
  el.insertAdjacentHTML("afterbegin", `<section class="network-action-result" aria-live="polite"><p>${escapeHtml(t(messageKey))}</p><p class="result-muted">${escapeHtml(t("toolkit.network.target.previousSnapshot"))}</p></section>`);
}

function confirmNetworkRepair(flushOnly) {
  return new Promise((resolve) => {
    const dialog = document.createElement("dialog");
    dialog.className = "format-dialog network-repair-dialog";
    dialog.setAttribute("aria-labelledby", "network-repair-title");
    dialog.innerHTML = `<form class="format-dialog-form">
      <div class="format-dialog-header"><h2 id="network-repair-title">${escapeHtml(t(flushOnly ? "toolkit.network.target.confirmFlushTitle" : "toolkit.network.reset.chooseTitle"))}</h2></div>
      ${flushOnly ? `<p>${escapeHtml(t("toolkit.network.target.confirmFlushSummary"))}</p>` : `<div class="format-mode-group">
        ${[
          ["services", "toolkit.network.reset.services", "toolkit.network.target.confirmSummary"],
          ["dns", "toolkit.network.flushDns", "toolkit.network.reset.dnsHint"],
          ["winsock", "toolkit.network.reset.winsock", "toolkit.network.reset.winsockHint"],
          ["tcpip", "toolkit.network.reset.tcpip", "toolkit.network.reset.tcpipHint"],
          ["register_dns", "toolkit.network.reset.registerDns", "toolkit.network.reset.registerDnsHint"],
          ["ip_release", "toolkit.network.reset.ipRelease", "toolkit.network.reset.ipReleaseHint"],
          ["ip_renew", "toolkit.network.reset.ipRenew", "toolkit.network.reset.ipRenewHint"],
        ].map(([value, label, hint]) => `<label class="format-mode-card ${value === "services" ? "is-selected" : ""} ${["winsock", "tcpip"].includes(value) ? "format-mode-card-danger" : ""}">
          <input type="radio" name="network-action" value="${value}" ${value === "services" ? "checked autofocus" : ""} required />
          <span><strong>${escapeHtml(t(label))}</strong><small>${escapeHtml(t(hint))}</small></span>
        </label>`).join("")}
      </div>`}
      <p class="result-muted network-repair-scope">${escapeHtml(t("toolkit.network.target.confirmScope"))}</p>
      <p class="info-banner network-reset-notice hidden">${escapeHtml(t("toolkit.network.reset.notice"))}</p>
      <div class="format-dialog-actions"><button type="button" class="btn btn-default network-repair-cancel" ${flushOnly ? "autofocus" : ""}>${escapeHtml(t("toolkit.network.target.cancel"))}</button><button type="submit" class="btn btn-accent">${escapeHtml(t("toolkit.network.target.confirmRun"))}</button></div>
    </form>`;
    document.body.appendChild(dialog);
    let settled = false;
    const finish = (confirmed) => {
      if (settled) return;
      settled = true;
      resolve(confirmed);
      dialog.close();
    };
    dialog.addEventListener("change", () => {
      const action = dialog.querySelector("input:checked")?.value;
        const resetRequiresSystemNotice = ["winsock", "tcpip"].includes(action);
        dialog.querySelectorAll(".format-mode-card").forEach((card) => card.classList.toggle("is-selected", card.querySelector("input").checked));
        dialog.querySelector(".network-repair-scope").classList.toggle("hidden", resetRequiresSystemNotice);
        dialog.querySelector(".network-reset-notice").classList.toggle("hidden", !resetRequiresSystemNotice);
        const submit = dialog.querySelector('[type="submit"]');
        submit.classList.toggle("btn-danger", resetRequiresSystemNotice);
        submit.classList.toggle("btn-accent", !resetRequiresSystemNotice);
      });
    dialog.querySelector("form").addEventListener("submit", (event) => {
      event.preventDefault();
      finish(flushOnly ? "dns" : dialog.querySelector("input:checked")?.value);
    });
    dialog.querySelector(".network-repair-cancel").addEventListener("click", () => finish(false));
    dialog.addEventListener("close", () => { if (!settled) resolve(false); dialog.remove(); });
    dialog.showModal();
  });
}

function renderNetworkResetResult(result) {
  const key = result.needs_admin ? "toolkit.repairResult.adminBanner"
    : !result.started ? "toolkit.network.reset.notStarted"
      : result.timed_out ? "toolkit.network.reset.timeout"
        : result.error || result.exit_code !== 0 ? "toolkit.network.reset.failed"
          : "toolkit.network.reset.submitted";
  const el = clearNetworkConclusion();
  el.className = "result-panel result-warn";
  el.insertAdjacentHTML("afterbegin", `<section class="network-action-result" aria-live="polite">
    <h3 class="repair-verdict warn">${escapeHtml(t(key))}</h3>
    ${result.started ? `<p class="result-muted">${escapeHtml(t("toolkit.network.target.previousSnapshot"))}</p>${result.requires_restart ? `<p class="info-banner">${escapeHtml(t("toolkit.network.reset.restart"))}</p>` : `<p>${escapeHtml(t("toolkit.network.reset.partialNotice"))}</p>`} ` : ""}
    ${result.output ? `<div class="result-section"><div class="result-section-title">${escapeHtml(t("toolkit.network.reset.output"))}</div><pre class="network-reset-output">${escapeHtml(result.output)}</pre></div>` : ""}
    ${result.output_truncated ? `<p class="result-muted">${escapeHtml(t("toolkit.network.reset.truncated"))}</p>` : ""}
    ${result.error ? renderOperationError(result.error, "network_reset_stack", "toolkit.network.target.operationFailed") : ""}
  </section>`);
  return key;
}

const PLAYBACK_CATEGORY_ORDER = ["speakers", "headphones", "digital", "line", "other"];
const CAPTURE_CATEGORY_ORDER = ["microphone", "headset", "line", "other"];

function uniqueAudioDevices(devices) {
  const byId = new Map();
  for (const d of devices ?? []) {
    if (d?.id && !byId.has(d.id)) byId.set(d.id, d);
  }
  return [...byId.values()].sort(
    (a, b) =>
      Number(b.is_default) - Number(a.is_default)
      || String(a.name).localeCompare(String(b.name))
      || String(a.id).localeCompare(String(b.id)),
  );
}

function groupByCategory(devices, order) {
  const grouped = new Map();
  for (const d of uniqueAudioDevices(devices)) {
    const cat = order.includes(d.category) ? d.category : "other";
    if (!grouped.has(cat)) grouped.set(cat, []);
    grouped.get(cat).push(d);
  }
  return order
    .filter((cat) => grouped.has(cat))
    .map((cat) => ({ category: cat, devices: grouped.get(cat) }));
}

function audioLevel(value) {
  return Number.isInteger(value) && value >= 0 && value <= 100 ? value : null;
}

function audioStep(step) {
  return Number.isInteger(step?.count) && step.count > 1 && step.count <= 0xffffffff
    && Number.isInteger(step.index) && step.index >= 0 && step.index < step.count ? step : null;
}

function renderVolumeTrack(device, percent) {
  const step = !device.registry_only && audioStep(device.volume_step);
  if (percent === null && !step) return `<span class="result-muted">${escapeHtml(t("toolkit.audio.volumeUnavailable"))}</span>`;
  const deviceId = escapeHtml(device.id);
  const volume = escapeHtml(t("toolkit.audio.volume"));
  const button = (up) => {
    if (!step) return "";
    const label = escapeHtml(t(up ? "toolkit.audio.raiseStep" : "toolkit.audio.lowerStep"));
    const boundary = up ? step.index === step.count - 1 : step.index === 0;
    return `<button type="button" class="btn btn-default btn-sm btn-audio-step" data-direction="${up ? "up" : "down"}" title="${label}" aria-label="${label}"${boundary ? " disabled" : ""}>${up ? "+" : "−"}</button>`;
  };
  return `<span class="audio-control-label">${volume}</span>
    <div class="audio-level-track" data-id="${deviceId}" data-kind="${escapeHtml(device.kind)}"${step ? ` data-index="${step.index}" data-count="${step.count}"` : ""}>
      ${button(false)}
      ${percent === null
        ? `<output class="audio-step-value" dir="ltr">${step.index} / ${step.count - 1}</output>`
        : `<input class="audio-volume-slider" type="range" min="0" max="100" step="1" value="${percent}" data-id="${deviceId}" aria-label="${volume}" />`}
      ${button(true)}
      ${percent === null ? "" : `<span class="audio-level-reading" aria-live="polite">
        <output class="audio-volume-value">${percent}%</output>
        ${step && step.count > 101 ? `<small class="audio-step-value" dir="ltr">${step.index} / ${step.count - 1}</small>` : ""}
      </span>`}
    </div>`;
}

function renderAudioDeviceRow(d, oneClick) {
  const confirmedDefault = d.is_default && d.multimedia_default && !d.registry_only;
  const label = confirmedDefault ? "toolkit.audio.default"
    : d.is_default ? "toolkit.audio.consoleDefault" : "toolkit.audio.mediaDefault";
  const defaultMark = !d.registry_only && (d.is_default || d.multimedia_default)
    ? `<span class="result-badge result-badge-${confirmedDefault ? "ok" : "warn"}">${escapeHtml(t(label))}</span>`
    : d.registry_only || d.mapper_hint
      ? `<span class="result-badge result-badge-warn">${escapeHtml(t("toolkit.unknown"))}</span>`
      : "";
  const mapperHint = d.mapper_hint
    ? `<span class="advanced-only advanced-inline"> · Windows Sound Mapper · ${escapeHtml(t("toolkit.audio.default"))} (${escapeHtml(t("toolkit.unknown"))})</span>`
    : "";
  const isPlayback = (d.kind || "playback") === "playback";
  const mode = !d.registry_only && ["shared", "exclusive", "exclusive_priority"].includes(d.mode) ? d.mode : "unknown";
  const allowsExclusive = mode === "exclusive" || mode === "exclusive_priority";
  const prioritizesExclusive = mode === "exclusive_priority";
  const volume = d.registry_only ? null : audioLevel(d.volume_percent);
  const muted = !d.registry_only && typeof d.is_muted === "boolean" ? d.is_muted : null;
  const modeControl = isPlayback && mode === "unknown"
    ? `<p class="result-muted">${escapeHtml(t("toolkit.audio.allowExclusive"))} · ${escapeHtml(t("toolkit.unknown"))}</p>`
    : isPlayback
    ? `<details class="audio-advanced">
        <summary>${escapeHtml(t("toolkit.audio.advanced"))}</summary>
        <div class="audio-mode-options">
          <label class="audio-option">
            <input class="audio-exclusive-toggle" type="checkbox" data-setting="allow" data-id="${escapeHtml(d.id)}" data-kind="${escapeHtml(d.kind || "playback")}"${allowsExclusive ? " checked" : ""} />
            <span><strong>${escapeHtml(t("toolkit.audio.allowExclusive"))}</strong><small>${escapeHtml(t("toolkit.audio.allowExclusiveHint"))}</small></span>
          </label>
          <label class="audio-option${allowsExclusive ? "" : " is-disabled"}">
            <input class="audio-exclusive-toggle" type="checkbox" data-setting="priority" data-id="${escapeHtml(d.id)}" data-kind="${escapeHtml(d.kind || "playback")}"${prioritizesExclusive ? " checked" : ""}${allowsExclusive ? "" : " disabled"} />
            <span><strong>${escapeHtml(t("toolkit.audio.exclusivePriority"))}</strong><small>${escapeHtml(t("toolkit.audio.exclusivePriorityHint"))}</small></span>
          </label>
          <p class="result-muted">${escapeHtml(t("toolkit.audio.modeAdminHint"))}</p>
        </div>
      </details>`
    : "";
  const volumeControl = `<div class="audio-volume-control">
    ${renderVolumeTrack(d, volume)}
        ${muted === null
          ? `<span class="result-muted">${escapeHtml(t("toolkit.audio.muteUnavailable"))}</span>`
          : `<button type="button" class="btn btn-default btn-sm btn-audio-mute${muted ? " is-active" : ""}" data-id="${escapeHtml(d.id)}" data-muted="${muted}" aria-pressed="${muted}">${escapeHtml(t(muted ? "toolkit.audio.unmute" : "toolkit.audio.mute"))}</button>`}
      </div>`;
  return `
    <li class="device-row audio-device-row" data-device-id="${escapeHtml(d.id)}">
      <div class="audio-device-heading">
        <div class="audio-device-info">
          <div class="device-name">${escapeHtml(d.name)} ${defaultMark}${mapperHint}</div>
        </div>
        ${oneClick ? `<button type="button" class="btn btn-default btn-sm btn-audio-default" data-id="${escapeHtml(d.id)}" data-kind="${escapeHtml(d.kind || "playback")}"${confirmedDefault || d.registry_only ? " disabled" : ""}>${escapeHtml(t("toolkit.audio.setDefault"))}</button>` : ""}
      </div>
      <div class="result-muted mono advanced-only">Endpoint ID: ${escapeHtml(d.id)}</div>
      ${volumeControl}
      ${modeControl}
    </li>`;
}

function renderAudioCategoryGroups(groups, emptyKey, oneClick) {
  if (!groups.length) {
    return `<p class="result-muted audio-empty">${escapeHtml(t(emptyKey))}</p>`;
  }
  return groups
    .map(
      (g) => `
    <div class="audio-category-group">
      <div class="audio-category-title">${escapeHtml(t(`toolkit.audio.category.${g.category}`))}</div>
      <ul class="device-list audio-category-list">${g.devices.map((device) => renderAudioDeviceRow(device, oneClick)).join("")}</ul>
    </div>`,
    )
    .join("");
}

function audioIssue(report) {
  if (report.registry_fallback || !report.services || report.service_error || report.role_errors?.length) return "overview.checkFailed";
  if (!report.playback?.length && !report.capture?.length) return "overview.health.audioMissing";
  if (report.services.issues?.length) return "overview.health.audioIssue";
  if (!["Audiosrv", "AudioEndpointBuilder"].every((name) =>
    report.services.services?.some((svc) => svc.name === name && svc.state === "Running" && svc.start_mode && svc.start_mode !== "Disabled")
  )) return "overview.checkFailed";
  if (!report.playback?.length) return "toolkit.audio.repair.finding.no_playback";
  const output = report.playback.find((device) => device.is_default);
  if (!output) return "toolkit.audio.repair.finding.no_default_playback";
  if (!output.multimedia_default) {
    return report.playback.some((device) => device.multimedia_default)
      ? "toolkit.audio.roleMismatch" : "overview.checkFailed";
  }
  const input = report.capture?.find((device) => device.is_default);
  if (report.capture?.length && !input?.multimedia_default) {
    return input && report.capture.some((device) => device.multimedia_default)
      ? "toolkit.audio.roleMismatch" : "overview.checkFailed";
  }
  if (output.registry_only) return "overview.checkFailed";
  if (output.is_muted === true) return "toolkit.audio.repair.finding.muted";
  if (output.volume_percent === 0) return "toolkit.audio.repair.finding.zero_volume";
  if (typeof output.is_muted !== "boolean" || audioLevel(output.volume_percent) === null) return "toolkit.audio.repair.finding.volume_unknown";
  return null;
}

let audioRequestId = 0;
const pendingLevels = new WeakMap();

function displayedStep(track) {
  return audioStep({ index: Number(track?.dataset?.index), count: Number(track?.dataset?.count) });
}

function updateStepButtons(track, step, busy = false) {
  if (!track?.querySelectorAll) return;
  if (step) {
    track.dataset.index = String(step.index);
    track.dataset.count = String(step.count);
    const value = track.querySelector(".audio-step-value");
    if (value) value.textContent = `${step.index} / ${step.count - 1}`;
  } else {
    delete track.dataset.index;
    delete track.dataset.count;
    track.querySelector(".audio-step-value")?.remove();
  }
  for (const button of track.querySelectorAll(".btn-audio-step")) {
    button.disabled = busy || !step || (button.dataset.direction === "up" ? step.index === step.count - 1 : step.index === 0);
  }
}

function displayVolume(slider, percent) {
  slider.value = String(percent);
  const output = slider.parentElement?.querySelector(".audio-volume-value");
  if (output) output.textContent = `${percent}%`;
}

async function stepAudioVolume(button, showToast) {
  const track = button.closest(".audio-level-track");
  const displayed = displayedStep(track);
  if (!displayed || !button.isConnected || button.disabled || !track.dataset.id) return;
  const { id: deviceId, kind } = track.dataset;
  if (!["up", "down"].includes(button.dataset.direction)) return;
  const increase = button.dataset.direction === "up";
  const next = displayed.index + (increase ? 1 : -1);
  if (next < 0 || next >= displayed.count) return;
  const slider = track.querySelector(".audio-volume-slider");
  if (slider?.disabled || pendingLevels.has(slider)) return;
  if (slider) slider.disabled = true;
  updateStepButtons(track, displayed, true);
  const current = () => button.isConnected && track.dataset.id === deviceId && track.dataset.kind === kind;
  try {
    const result = await invoke("step_audio_volume", { deviceId, kind, displayed, increase });
    if (!current()) return;
    const step = audioStep(result?.step);
    if (result?.confirmed !== true || step?.index !== next || step.count !== displayed.count) {
      throw new Error("audio_step:unconfirmed");
    }
    if (Boolean(slider) !== (audioLevel(result.percent) !== null)) {
      await refreshAudioDefaults(false);
      return;
    }
    if (slider) displayVolume(slider, result.percent);
    updateStepButtons(track, step);
  } catch (err) {
    notifyOperationError(showToast, err, "step_audio_volume");
    if (current()) await refreshAudioDefaults(false);
  } finally {
    if (current()) {
      if (slider) slider.disabled = false;
      updateStepButtons(track, displayedStep(track));
    }
  }
}

// A hardware write can take several reads to settle. Keep the last explicit
// change while it is pending, without queueing intermediate slider positions.
async function commitAudioLevel(slider, showToast) {
  const deviceId = slider.dataset.id;
  const requested = audioLevel(Number(slider.value));
  if (!deviceId || slider.disabled || !slider.isConnected || requested === null) return;
  const pending = pendingLevels.get(slider);
  if (pending) {
    if (pending.deviceId === deviceId) pending.next = requested;
    return;
  }
  const state = { deviceId, next: requested };
  pendingLevels.set(slider, state);
  const track = slider.parentElement;
  updateStepButtons(track, displayedStep(track), true);
  const current = () => slider.isConnected && slider.dataset.id === deviceId;
  try {
    while (current() && state.next !== null) {
      const percent = state.next;
      state.next = null;
      const result = await invoke("set_audio_volume", { deviceId, percent });
      if (!current()) return;
      const actual = audioLevel(result?.percent);
      if (actual === null || typeof result.confirmed !== "boolean") throw new Error("audio_volume:verification_unavailable");
      updateStepButtons(track, audioStep(result.step), true);
      if (state.next === percent || state.next === actual) state.next = null;
      if (state.next === null && Number(slider.value) === percent) {
        displayVolume(slider, actual);
        if (!result.confirmed) showToast(t("toolkit.audio.volumeObserved", { requested: percent, actual }), true);
      }
    }
  } catch (err) {
    notifyOperationError(showToast, err, "set_audio_volume");
    if (current()) await refreshAudioDefaults(false);
  } finally {
    pendingLevels.delete(slider);
    if (current()) updateStepButtons(track, displayedStep(track));
  }
}

async function refreshAudioDefaults(showProgress) {
  const requestId = ++audioRequestId;
  const panel = $("audio-result");
  if (showProgress) {
    setPanel(panel, "loading", `<p class="result-empty">${escapeHtml(t("toolkit.loading"))}</p>`);
  }
  try {
    const report = await invoke("diagnose_audio");
    if (requestId === audioRequestId) renderAudioReport(report);
  } catch (err) {
    if (requestId === audioRequestId) {
      setPanel(panel, "warn", renderOperationError(err, "diagnose_audio"));
    }
  }
}

export function renderAudioReport(report) {
  ++audioRequestId;
  const oneClick = report.one_click_available === true;
  const el = $("audio-result");
  const healthy = Boolean(report.services && !report.services.issues?.length);
  const playbackGroups = groupByCategory(report.playback ?? report.devices?.filter((d) => d.kind !== "capture"), PLAYBACK_CATEGORY_ORDER);
  const captureGroups = groupByCategory(report.capture ?? report.devices?.filter((d) => d.kind === "capture"), CAPTURE_CATEGORY_ORDER);
  const deviceCount = (report.playback?.length ?? 0) + (report.capture?.length ?? 0);
  let state = healthy ? "ok" : "warn";
  let guide = healthy
    ? renderGuidance("ok", "toolkit.audio.guide.okTitle", "toolkit.audio.guide.okSummary")
    : renderGuidance("warn", "toolkit.audio.guide.serviceTitle", "toolkit.audio.guide.serviceSummary", ["toolkit.audio.guide.serviceStep1", "toolkit.audio.guide.serviceStep2"]);
  const issue = audioIssue(report);
  if (report.registry_fallback || !report.services || report.service_error || report.role_errors?.length) {
    state = "warn";
    guide = renderGuidance("warn", "toolkit.unknown", "errors.detectionFailed");
    if (report.registry_fallback) {
      guide += `<p class="result-muted mono advanced-only">Windows Registry · MMDevices</p>`;
    }
  } else if (deviceCount === 0) {
    state = "crit";
    guide = renderGuidance("crit", "toolkit.audio.guide.noDeviceTitle", "toolkit.audio.guide.noDeviceSummary", ["toolkit.audio.guide.noDeviceStep1", "toolkit.audio.guide.noDeviceStep2", "toolkit.audio.guide.noDeviceStep3"]);
  } else if (healthy && issue) {
    state = "warn";
    guide = renderGuidance("warn", "overview.healthOverall.warn", issue);
  }

  setPanel(
    el,
    state,
    `
    ${guide}
    <div class="result-head">
      <span class="result-badge result-badge-${state}">${escapeHtml(t(`toolkit.verdict.${state}`))}</span>
    </div>
    <div class="audio-io-grid">
      <section class="audio-io-section">
        <div class="audio-io-heading"><span>${escapeHtml(t("toolkit.audio.outputTitle"))}</span><span class="audio-device-count">${report.playback?.length ?? 0}</span></div>
        ${renderAudioCategoryGroups(playbackGroups, "toolkit.audio.noOutputDevices", oneClick)}
      </section>
      <section class="audio-io-section">
        <div class="audio-io-heading"><span>${escapeHtml(t("toolkit.audio.inputTitle"))}</span><span class="audio-device-count">${report.capture?.length ?? 0}</span></div>
        ${renderAudioCategoryGroups(captureGroups, "toolkit.audio.noInputDevices", oneClick)}
      </section>
    </div>
    ${report.service_error ? renderOperationError(report.service_error, "audio_services") : ""}
    ${report.role_errors?.length ? renderOperationError(report.role_errors.join(" · "), "audio_defaults") : ""}
    <div class="audio-services">${renderServicesBlock(report.services, "toolkit.audio.servicesTitle", Boolean(report.service_error))}</div>
  `,
  );
}

function confirmAudioRepair() {
  return new Promise((resolve) => {
    const dialog = document.createElement("dialog");
    dialog.className = "format-dialog";
    dialog.setAttribute("aria-labelledby", "audio-repair-title");
    dialog.setAttribute("aria-describedby", "audio-repair-risk");
    dialog.innerHTML = `
      <form class="format-dialog-form">
        <div class="format-dialog-header">
          <h2 id="audio-repair-title">${escapeHtml(t("toolkit.audio.repair.confirmTitle"))}</h2>
          <p>${escapeHtml(t("toolkit.audio.repair.confirmSummary"))}</p>
        </div>
        <div id="audio-repair-risk" class="format-danger-notice">${escapeHtml(t("toolkit.audio.repair.confirmRisk"))}</div>
        <div class="format-dialog-actions">
          <button type="button" class="btn btn-default audio-repair-cancel" autofocus>${escapeHtml(t("toolkit.audio.repair.cancel"))}</button>
          <button type="submit" class="btn btn-accent">${escapeHtml(t("toolkit.audio.repair.confirmRun"))}</button>
        </div>
      </form>`;
    document.body.appendChild(dialog);
    let settled = false;
    const finish = (confirmed) => {
      if (settled) return;
      settled = true;
      resolve(confirmed);
      dialog.close();
    };
    dialog.querySelector("form").addEventListener("submit", (event) => {
      event.preventDefault();
      finish(true);
    });
    dialog.querySelector(".audio-repair-cancel").addEventListener("click", () => finish(false));
    dialog.addEventListener("close", () => {
      if (!settled) resolve(false);
      dialog.remove();
    });
    dialog.showModal();
  });
}

function audioRepairOutcome(result) {
  return result.after && !result.verification_error
    && ["recovered", "ready", "needs_attention"].includes(result.outcome)
    ? result.outcome : "unverified";
}

function renderAudioRepairResult(result) {
  const outcome = audioRepairOutcome(result);
  const errors = result.service_errors ?? [];
  const warning = outcome === "needs_attention" || outcome === "unverified"
    || result.needs_admin || errors.length > 0;
  const serviceLabels = { Audiosrv: "audio", AudioEndpointBuilder: "audio_endpoint" };
  const completed = (result.services_restarted ?? []).map((name) => {
    const labelId = serviceLabels[name];
    return labelId ? formatServiceLabel(labelId) : t("toolkit.audio.repair.audioService");
  });
  const findingIds = new Set(["service_issue", "no_playback", "no_default_playback", "muted", "zero_volume", "volume_unknown", "role_mismatch", "role_unknown"]);
  const findings = (result.findings ?? [])
    .filter((finding) => findingIds.has(finding))
    .map((finding) => {
      if (finding === "role_mismatch") return t("toolkit.audio.roleMismatch");
      if (finding === "role_unknown") return t("errors.detectionFailed");
      return t(`toolkit.audio.repair.finding.${finding}`);
    });
  return `<section class="audio-repair-result" aria-live="polite">
    <h3 class="repair-verdict ${warning ? "warn" : "ok"}">${escapeHtml(t(`toolkit.audio.repair.outcome.${outcome}`))}</h3>
    <p>${escapeHtml(t(`toolkit.audio.repair.summary.${outcome}`))}</p>
    ${result.needs_admin ? `<p class="info-banner">${escapeHtml(t("toolkit.audio.repair.needsAdmin"))}</p>` : ""}
    <div class="result-section">
      <div class="result-section-title">${escapeHtml(t("toolkit.audio.repair.actionsTitle"))}</div>
      ${renderList(completed, t("toolkit.audio.repair.noActions"))}
    </div>
    ${findings.length ? renderList(findings, "") : ""}
    ${errors.length ? `<div class="result-section">
      <div class="result-section-title">${escapeHtml(t("toolkit.audio.repair.errorsTitle", { n: errors.length }))}</div>
      ${errors.map((error) => renderOperationError(error, "restart_audio_services", "toolkit.audio.repair.serviceFailed")).join("")}
    </div>` : ""}
    ${result.before_error ? renderOperationError(result.before_error, "audio_before_repair", "toolkit.audio.repair.beforeFailed") : ""}
    ${result.verification_error ? renderOperationError(result.verification_error, "audio_after_repair", "toolkit.audio.repair.verificationFailed") : ""}
    ${!result.after ? `<p class="result-msg warn">${escapeHtml(t("toolkit.audio.repair.previousSnapshot"))}</p>` : ""}
  </section>`;
}

function usbSlotForVolume(device, volume) {
  const letter = volume.letter.replace(":", "").toUpperCase();
  return (device.slots ?? []).find((slot) =>
    (volume.disk_number != null && slot.disk_number === volume.disk_number)
      || (slot.volume_letters ?? []).some((slotLetter) => slotLetter.replace(":", "").toUpperCase() === letter),
  );
}

function normalizeUsbVolume(device, volume) {
  const slot = device.device_kind === "card_reader" ? usbSlotForVolume(device, volume) : null;
  return slot?.access_state === "no_media"
    ? { ...volume, access_state: "no_media" }
    : volume;
}

function renderUsbFormatButton(volume) {
  const letter = volume.letter.replace(":", "").toUpperCase();
  return `<button type="button" class="btn btn-danger-quiet btn-sm btn-usb-format" data-letter="${escapeHtml(letter)}" data-label="${escapeHtml(volume.label || "")}" data-filesystem="${escapeHtml(volume.filesystem || "")}" data-size="${escapeHtml(volume.size_gb?.toFixed(1) || "0.0")}">${escapeHtml(t("toolkit.usb.format", { letter }))}</button>`;
}

function usbAccessLabel(state) {
  const key = `toolkit.usb.access.${state}`;
  const label = t(key);
  return label === key ? t("toolkit.usb.access.unknown") : label;
}

function usbVolumeDetail(volume) {
  if (volume.access_state !== "ready") return usbAccessLabel(volume.access_state);
  const total = Math.max(0, Number(volume.size_gb) || 0);
  const free = Math.min(total, Math.max(0, Number(volume.free_gb) || 0));
  const used = Math.max(0, total - free);
  return t("toolkit.usb.capacitySummary", {
    label: volume.label,
    letter: volume.letter,
    filesystem: volume.filesystem,
    used: used.toFixed(1),
    total: total.toFixed(1),
    free: free.toFixed(1),
  });
}

function renderUnlockActions(volumes) {
  return volumes.filter((volume) => volume.access_state === "locked").map((volume) => {
    const letter = volume.letter.replace(":", "").toUpperCase();
    return `<button type="button" class="btn btn-accent btn-sm btn-usb-unlock" data-letter="${escapeHtml(letter)}">${escapeHtml(letter)}: · ${escapeHtml(t("toolkit.usb.unlock"))}</button>`;
  }).join("");
}

function renderUsageActions(volumes) {
  const ready = volumes.filter((v) => v.access_state === "ready");
  return ready.map((volume) => {
    const letter = escapeHtml(volume.letter.replace(":", "").toUpperCase());
    return `<button type="button" class="btn btn-default btn-sm btn-usb-scan-lock" data-letter="${letter}">${ready.length > 1 ? letter + ": · " : ""}${escapeHtml(t("toolkit.usb.scanLock"))}</button>`;
  }).join("");
}

function renderUsageLists(letters) {
  return [...new Set(letters)].map((letter) => `<ul class="lock-list usb-lock-list" id="usb-locks-${escapeHtml(letter)}"></ul>`).join("");
}

function renderCardReaderSlots(device, drivesByLetter) {
  return (device.slots ?? []).map((slot, index) => {
    const letters = (slot.volume_letters ?? []).map((letter) => letter.replace(":", "").toUpperCase());
    const volumes = letters
      .map((letter) => drivesByLetter.get(letter))
      .filter(Boolean)
      .map((volume) => normalizeUsbVolume(device, volume));
    const readyVolume = volumes.find((volume) => volume.access_state === "ready");
    const blockedVolume = volumes.find((v) => v.access_state === "locked") ?? volumes.find((v) => v.access_state === "unavailable");
    const state = slot.access_state === "no_media"
      ? "no_media"
      : blockedVolume?.access_state || (readyVolume ? "mounted" : slot.access_state || "unknown");
    const letter = letters[0] || "";
    const detail = state === "no_media"
      ? t("toolkit.usb.cardReader.emptySlotDetail", { letter: letter ? `${letter}:` : t("toolkit.usb.cardReader.noLetter") })
      : volumes.length
        ? volumes.map(usbVolumeDetail).join("\n")
        : t(`toolkit.usb.access.${state}Hint`) !== `toolkit.usb.access.${state}Hint`
          ? t(`toolkit.usb.access.${state}Hint`)
          : t("toolkit.usb.cardReader.slotIssueDetail");
    let actions = renderUnlockActions(volumes);
    if (readyVolume) {
      const readyLetter = readyVolume.letter.replace(":", "").toUpperCase();
      actions += `${renderUsageActions(volumes)}
        ${volumes.filter((v) => v.access_state === "ready").map(renderUsbFormatButton).join("")}
        <button type="button" class="btn btn-default btn-sm btn-usb-eject" data-letter="${escapeHtml(readyLetter)}">${escapeHtml(t("toolkit.usb.eject"))}</button>`;
    }
    return `<div class="card-reader-slot card-reader-slot-${state === "no_media" ? "empty" : blockedVolume ? "warn" : "ready"}">
      <div class="card-reader-slot-main">
        <div class="card-reader-slot-title">${escapeHtml(t("toolkit.usb.cardReader.slot", { n: index + 1 }))} <span class="result-badge result-badge-${state === "no_media" || state === "mounted" && readyVolume ? "ok" : "warn"}">${escapeHtml(state === "no_media" ? t("toolkit.usb.cardReader.emptySlot") : t(`toolkit.usb.access.${state}`))}</span></div>
        <div class="result-muted usb-volume-summary">${escapeHtml(detail)}</div>
        <div class="result-muted mono advanced-only">${escapeHtml(slot.instance_id || "")}${slot.disk_number != null ? ` · Disk ${escapeHtml(slot.disk_number)}` : ""}</div>
      </div>
      <div class="card-reader-slot-actions">${actions}</div>
      ${renderUsageLists(letters)}
    </div>`;
  }).join("");
}

let usbRequestId = 0;
const usbTargets = new WeakMap();
const usbFormatTargets = new WeakMap();

async function ejectUsbVolume(letter, expectedVolumeId) {
  const result = await invoke("usb_eject", { driveLetter: `${letter}:`, expectedVolumeId });
  const ids = result?.ejected_volume_ids;
  if (!result?.status || (result.status === "ejected" && (result.data_removed
      || !Array.isArray(ids) || ids.some((id) => typeof id !== "string" || !id)
      || !ids.some((id) => id.toLowerCase() === expectedVolumeId.toLowerCase())))) {
    throw new Error("usb_eject:outcome_unknown");
  }
  return result;
}

export function applyUsbProgress({ request_id, report, error }) {
  if (request_id !== usbRequestId) return;
  // A cached deep result can arrive even before the initial IPC response.
  ++usbRequestId;
  if (report) return renderUsbReport(report);
  const panel = $("usb-result");
  const hint = panel.querySelector("[data-usb-completion]");
  const html = renderOperationError(error, "diagnose_usb_background");
  if (hint) {
    panel.className = "result-panel result-warn";
    hint.innerHTML = html;
  } else {
    setPanel(panel, "warn", html);
  }
}

async function refreshUsbAfterAction(showToast) {
  const requestId = ++usbRequestId;
  try {
    const report = await invoke("diagnose_usb");
    if (requestId !== usbRequestId) return null;
    renderUsbReport(report);
    return report;
  } catch (error) {
    if (requestId === usbRequestId) {
      setPanel($("usb-result"), "warn", renderOperationError(error, "diagnose_usb"));
      notifyOperationError(showToast, error, "diagnose_usb", "errors.detectionFailed");
    }
    return null;
  }
}

function cardReaderIssue(report) {
  return (report.devices ?? []).some((device) => device.device_kind === "card_reader"
    && (device.slots ?? []).some((slot) => !["mounted", "no_media"].includes(slot.access_state)));
}

function usbIssue(report) {
  const devices = report.devices ?? [];
  const drives = report.drives ?? [];
  if (report.complete === false) return "overview.checkFailed";
  if (devices.some((device) => device.slots?.some((slot) => slot.storage_warning))) return "toolkit.usb.storageWarning";
  if (devices.some((device) => device.problem_code != null && device.problem_code !== 0)) return "toolkit.usb.guide.driverTitle";
  if (report.topology_error || devices.some((device) => device.problem_code == null)) return "overview.checkFailed";
  if (report.service_error || !report.services) return "overview.checkFailed";
  if (devices.some((device) => device.device_kind === "card_reader" && !device.slots?.length)) return "overview.checkFailed";
  const volumes = drives.map((drive) => {
    const device = devices.find((item) => item.volume_letters?.some((letter) =>
      letter.replace(":", "").toUpperCase() === drive.letter.replace(":", "").toUpperCase()));
    return device ? normalizeUsbVolume(device, drive) : drive;
  });
  if ([...volumes, ...devices].some((item) => item.access_state === "locked")) return "toolkit.usb.guide.lockedTitle";
  if (cardReaderIssue(report)) return "toolkit.usb.guide.cardIssueTitle";
  if (report.bitlocker_error) return "toolkit.usb.bitlockerUnknown";
  const readable = new Set(volumes.filter((volume) => volume.access_state === "ready")
    .map((volume) => volume.letter.replace(":", "").toUpperCase()));
  if (devices.some((device) => device.device_kind !== "card_reader"
        && !device.volume_letters?.some((letter) => readable.has(letter.replace(":", "").toUpperCase())))
      || volumes.some((volume) => !["ready", "no_media"].includes(volume.access_state))
      || devices.some((device) => device.access_state === "unavailable")) return "toolkit.usb.guide.noVolumeTitle";
  if (report.services.issues?.length) return "toolkit.services.issues";
  return null;
}

function renderUsbReport(report) {
  const el = $("usb-result");
  const completionHint = report.complete === false
    ? `<div data-usb-completion><p class="result-muted">${escapeHtml(t("toolkit.loading"))}</p></div>`
    : "";
  const drivesByLetter = new Map((report.drives ?? []).map((drive) => [drive.letter.replace(":", "").toUpperCase(), drive]));
  const claimedLetters = new Set();
  const groups = (report.devices ?? []).map((device) => {
    const letters = (device.volume_letters ?? []).map((letter) => letter.replace(":", "").toUpperCase());
    letters.forEach((letter) => claimedLetters.add(letter));
    return {
      device,
      letters,
      volumes: letters.map((letter) => drivesByLetter.get(letter)).filter(Boolean).map((volume) => normalizeUsbVolume(device, volume)),
    };
  });
  for (const drive of report.drives ?? []) {
    const letter = drive.letter.replace(":", "").toUpperCase();
    if (!claimedLetters.has(letter)) {
      groups.push({
        device: { name: drive.label, access_state: drive.access_state || "unknown", device_kind: "unknown", volume_letters: [drive.letter] },
        letters: [letter],
        volumes: [drive],
      });
    }
  }
  const groupRows = groups.map(({ device, letters, volumes }) => {
    const volumeState = volumes.some((v) => v.access_state === "locked") ? "locked"
      : volumes.find((v) => v.access_state === "unavailable")?.access_state;
    // A readable volume is authoritative for what the user can actually do. Some
    // enclosures also expose an offline virtual-CD LUN, which must not make the
    // accessible data disk look offline.
    const hasReadyVolume = volumes.some((volume) => volume.access_state === "ready");
    const isCardReader = device.device_kind === "card_reader";
    const nonEmptyVolumes = volumes.filter((volume) => volume.access_state !== "no_media");
    const accessState = isCardReader
      ? (hasReadyVolume ? "mounted" : volumeState || device.access_state || "no_media")
      : volumeState || (hasReadyVolume ? "mounted" : device.access_state) || "unknown";
    const needsAccess = ["locked", "unavailable"].includes(accessState);
    const readyVolumes = volumes.filter((volume) => volume.access_state === "ready");
    const letter = (readyVolumes[0]?.letter || nonEmptyVolumes[0]?.letter || letters[0] || "").replace(":", "").toUpperCase();
    const slotIssues = isCardReader
      ? Math.max(
        (device.slots ?? []).filter((slot) => !["mounted", "no_media"].includes(slot.access_state)).length,
        nonEmptyVolumes.filter((volume) => volume.access_state !== "ready").length,
      )
      : 0;
    const statusText = isCardReader
      ? readyVolumes.length
        ? slotIssues
          ? t("toolkit.usb.cardReader.partiallyReady", { ready: readyVolumes.length, issues: slotIssues })
          : t("toolkit.usb.cardReader.ready", { n: readyVolumes.length })
        : nonEmptyVolumes.length || slotIssues || !device.slots?.length
          ? t("toolkit.usb.cardReader.needsAttention")
          : t("toolkit.usb.cardReader.empty")
      : usbAccessLabel(accessState);
    const warnings = (device.slots ?? []).filter((slot) => slot.storage_warning);
    const statusWarn = warnings.length > 0 || device.problem_code !== 0 || (!isCardReader && (needsAccess || !hasReadyVolume))
      || (isCardReader && (slotIssues > 0 || !device.slots?.length));
    const volumeSummary = volumes.length
      ? volumes.map(usbVolumeDetail).join("\n")
      : t(`toolkit.usb.access.${accessState}Hint`) !== `toolkit.usb.access.${accessState}Hint`
        ? t(`toolkit.usb.access.${accessState}Hint`)
        : t("toolkit.usb.noMountedVolume");
    const formatActions = readyVolumes.map(renderUsbFormatButton).join("");
    const ejectLetters = nonEmptyVolumes.map((volume) => volume.letter.replace(":", "").toUpperCase());
    const actions = isCardReader
      ? ejectLetters.length
        ? `<button type="button" class="btn btn-accent btn-sm btn-usb-eject-all" data-letters="${escapeHtml(ejectLetters.join(","))}">${escapeHtml(t("toolkit.usb.cardReader.ejectAll"))}</button>`
        : ""
      : letter
      ? `${renderUnlockActions(volumes)}
         ${renderUsageActions(volumes)}
         ${formatActions}
         <button type="button" class="btn btn-accent btn-sm btn-usb-eject" data-letter="${escapeHtml(letter)}">${escapeHtml(t("toolkit.usb.ejectDevice"))}</button>`
      : "";
    return `<li class="device-row toolkit-device-row usb-device-row${isCardReader ? " card-reader-device-row" : ""}" data-drive="${escapeHtml(letter)}">
      <div class="toolkit-device-info">
        <div class="device-name">${escapeHtml(isGenericHardwareName(device.name) ? t("nav.usb") : device.name)} <span class="result-badge result-badge-${statusWarn ? "warn" : "ok"}">${escapeHtml(statusText)}</span></div>
        ${warnings.map((slot) => `<div class="result-msg warn">${escapeHtml((slot.volume_letters ?? []).join(" "))} ${escapeHtml(t("toolkit.usb.storageWarning"))}
          <span class="advanced-only mono">${escapeHtml(slot.storage_warning)}</span></div>`).join("")}
        ${isCardReader ? `<div class="card-reader-slots">${renderCardReaderSlots(device, drivesByLetter)}</div>` : `<div class="result-muted usb-volume-summary">${escapeHtml(volumeSummary)}</div>`}
        <div class="result-muted mono advanced-only">${escapeHtml(device.instance_id || device.physical_id || "")}${device.physical_id && device.physical_id !== device.instance_id ? ` · Container ${escapeHtml(device.physical_id)}` : ""}${device.disk_numbers?.length ? ` · Disk ${escapeHtml(device.disk_numbers.join(", "))}` : ""}</div>
      </div>
      <div class="toolkit-device-actions">${actions}</div>
      ${!isCardReader ? renderUsageLists(letters) : ""}
    </li>`;
  }).join("");
  const driveContent = groupRows
    ? `<ul class="device-list">${groupRows}</ul>`
    : report.complete === false || report.topology_error
      ? ""
      : `<p class="result-muted">${escapeHtml(t("toolkit.usb.noDrives"))}</p>`;

  const hasHardware = Boolean(report.devices?.length);
  const hasDrives = Boolean(report.drives?.length);
  const issue = usbIssue(report);
  const state = report.complete === false ? "loading" : issue ? "warn" : "ok";
  let guide = renderGuidance("ok", "toolkit.usb.guide.readyTitle", "toolkit.usb.guide.readySummary");
  if (report.complete === false) {
    guide = "";
  } else if (issue === "toolkit.usb.storageWarning") {
    guide = "";
  } else if (issue === "toolkit.usb.guide.driverTitle") {
    guide = renderGuidance("warn", "toolkit.usb.guide.driverTitle", "toolkit.usb.guide.driverSummary", ["toolkit.usb.guide.driverStep1", "toolkit.usb.guide.driverStep2"]);
  } else if (issue === "toolkit.usb.guide.lockedTitle") {
    guide = renderGuidance("warn", issue, "toolkit.usb.guide.lockedSummary", ["toolkit.usb.guide.lockedStep1", "toolkit.usb.guide.lockedStep2"]);
  } else if (report.topology_error || report.bitlocker_error || report.service_error) {
    guide = "";
  } else if (issue === "toolkit.usb.guide.cardIssueTitle") {
    guide = renderGuidance("warn", "toolkit.usb.guide.cardIssueTitle", "toolkit.usb.guide.cardIssueSummary", ["toolkit.usb.guide.cardIssueStep1", "toolkit.usb.guide.cardIssueStep2", "toolkit.usb.guide.cardIssueStep3"]);
  } else if (issue === "toolkit.usb.guide.noVolumeTitle") {
    guide = renderGuidance("warn", issue, "toolkit.usb.guide.noVolumeSummary", ["toolkit.usb.guide.noVolumeStep1", "toolkit.usb.guide.noVolumeStep2"]);
  } else if (issue === "toolkit.services.issues") {
    guide = renderGuidance("warn", "toolkit.usb.servicesTitle", issue);
  } else if (issue) {
    guide = renderGuidance("warn", "toolkit.unknown", "errors.detectionFailed");
  } else if (!hasHardware && !hasDrives) {
    guide = renderGuidance("ok", "toolkit.usb.guide.emptyTitle", "toolkit.usb.guide.emptySummary");
  } else if (hasHardware && (report.devices ?? []).every((device) => device.device_kind === "card_reader")
      && report.devices.every((device) => device.slots?.length && device.slots.every((slot) => slot.access_state === "no_media"))
      && !groups.some(({ volumes }) => volumes.some((volume) => volume.access_state === "ready"))) {
    guide = renderGuidance("ok", "toolkit.usb.cardReader.empty", "toolkit.usb.guide.emptySummary");
  }

  setPanel(
    el,
    state,
    `
    ${completionHint}
    ${guide}
    ${report.topology_error ? renderOperationError(report.topology_error, "usb_topology") : ""}
    ${report.bitlocker_error ? renderOperationError(report.bitlocker_error, "usb_bitlocker", "errors.detectionFailed", t("toolkit.usb.bitlockerUnknown")) : ""}
    ${report.service_error ? renderOperationError(report.service_error, "usb_services") : ""}
    ${renderServicesBlock(report.services, "toolkit.usb.servicesTitle", Boolean(report.service_error))}
    <div class="result-section">
      <div class="result-section-title">${escapeHtml(t("toolkit.usb.drivesTitle"))}</div>
      ${driveContent}
    </div>
  `,
  );
  // Hold the immutable identity shown to the user, even across a delayed confirmation.
  const identities = new Map([...drivesByLetter].map(([letter, drive]) => [letter, drive.volume_id]));
  const unlockIds = new Map([...drivesByLetter].filter(([, drive]) => drive.access_state === "locked")
    .map(([letter, drive]) => [letter, drive.unlock_volume_id ?? drive.volume_id]));
  for (const button of el.querySelectorAll(".btn-usb-format, .btn-usb-eject, .btn-usb-eject-all, .btn-usb-scan-lock, .btn-usb-unlock")) {
    const unlock = button.classList.contains("btn-usb-unlock");
    const format = button.classList.contains("btn-usb-format");
    const targets = unlock ? unlockIds : identities;
    const letters = (button.dataset.letters ?? button.dataset.letter).split(",");
    const drive = drivesByLetter.get(button.dataset.letter);
    const snapshot = drive?.format_snapshot;
    const needsReady = format || button.classList.contains("btn-usb-scan-lock");
    usbTargets.delete(button);
    usbFormatTargets.delete(button);
    if (report.complete !== true || letters.some((letter) => !targets.get(letter))
      || (needsReady && drive?.access_state !== "ready")
      || (format && (!Number.isInteger(snapshot?.serial) || snapshot.serial < 0 || snapshot.serial > 0xffffffff))) {
      button.disabled = true;
      button.title = t(report.complete === false ? "toolkit.loading" : "errors.detectionFailed");
    } else {
      usbTargets.set(button, targets);
      if (format) usbFormatTargets.set(button, Object.freeze({ ...snapshot }));
    }
  }
}

function openUsbFormatDialog({ letter, label, filesystem, size }) {
  return new Promise((resolve) => {
    const dialog = document.createElement("dialog");
    dialog.className = "format-dialog";
    const normalizedFs = ["NTFS", "EXFAT", "FAT32"].includes(String(filesystem).toUpperCase())
      ? String(filesystem).toUpperCase()
      : "EXFAT";
    const initialLabel = label && label !== `${letter}:` ? label : "";
    dialog.innerHTML = `
      <form class="format-dialog-form">
        <div class="format-dialog-header">
          <div class="format-warning-icon" aria-hidden="true">!</div>
          <div>
            <h2>${escapeHtml(t("toolkit.usb.formatTitle", { letter }))}</h2>
            <p>${escapeHtml(t("toolkit.usb.formatIntro"))}</p>
            <div class="format-target-summary">${escapeHtml(t("toolkit.usb.formatTarget", { letter, label: label || `${letter}:`, size, filesystem: filesystem || "—" }))}</div>
          </div>
        </div>
        <fieldset class="format-mode-group">
          <legend>${escapeHtml(t("toolkit.usb.formatMode"))}</legend>
          <label class="format-mode-card is-selected">
            <input type="radio" name="format-mode" value="quick" checked />
            <span><strong>${escapeHtml(t("toolkit.usb.quickFormat"))}</strong><small>${escapeHtml(t("toolkit.usb.quickFormatHint"))}</small></span>
          </label>
          <label class="format-mode-card format-mode-card-danger">
            <input type="radio" name="format-mode" value="full" />
            <span><strong>${escapeHtml(t("toolkit.usb.fullFormat"))}</strong><small>${escapeHtml(t("toolkit.usb.fullFormatHint"))}</small></span>
          </label>
        </fieldset>
        <div class="format-field-grid">
          <label class="format-field">
            <span>${escapeHtml(t("toolkit.usb.filesystem"))}</span>
            <select class="field-select" name="filesystem">
              <option value="NTFS"${normalizedFs === "NTFS" ? " selected" : ""}>NTFS</option>
              <option value="exFAT"${normalizedFs === "EXFAT" ? " selected" : ""}>exFAT</option>
              <option value="FAT32"${normalizedFs === "FAT32" ? " selected" : ""}>FAT32</option>
            </select>
            <small class="format-filesystem-hint"></small>
          </label>
          <label class="format-field">
            <span>${escapeHtml(t("toolkit.usb.volumeLabel"))}</span>
            <input class="format-text-input" name="label" maxlength="32" value="${escapeHtml(initialLabel)}" placeholder="${escapeHtml(t("toolkit.usb.volumeLabelPlaceholder"))}" />
          </label>
        </div>
        <div class="format-danger-notice" hidden>${escapeHtml(t("toolkit.usb.fullFormatDanger"))}</div>
        <label class="format-backup-check">
          <input type="checkbox" name="backup-confirmed" />
          <span>${escapeHtml(t("toolkit.usb.backupConfirmed"))}</span>
        </label>
        <label class="format-field format-letter-confirm" hidden>
          <span>${escapeHtml(t("toolkit.usb.typeDriveLetter", { letter }))}</span>
          <input class="format-text-input" name="letter-confirm" maxlength="2" autocomplete="off" placeholder="${escapeHtml(t("toolkit.usb.typeDriveLetterPlaceholder", { letter }))}" />
        </label>
        <div class="format-dialog-actions">
          <button type="button" class="btn btn-default format-cancel">${escapeHtml(t("toolkit.usb.cancelFormat"))}</button>
          <button type="submit" class="btn btn-danger format-confirm" disabled>${escapeHtml(t("toolkit.usb.confirmQuickFormat"))}</button>
        </div>
      </form>`;
    document.body.appendChild(dialog);
    enhanceSelectMenus(dialog);

    const form = dialog.querySelector("form");
    const confirmButton = dialog.querySelector(".format-confirm");
    const backup = form.elements.namedItem("backup-confirmed");
    const letterConfirm = form.elements.namedItem("letter-confirm");
    const filesystemSelect = form.elements.namedItem("filesystem");
    const labelInput = form.elements.namedItem("label");
    const dangerNotice = dialog.querySelector(".format-danger-notice");
    const letterConfirmField = dialog.querySelector(".format-letter-confirm");
    const filesystemHint = dialog.querySelector(".format-filesystem-hint");
    let settled = false;

    const selectedMode = () => form.elements.namedItem("format-mode").value;
    const update = () => {
      const full = selectedMode() === "full";
      dangerNotice.hidden = !full;
      letterConfirmField.hidden = !full;
      confirmButton.textContent = t(full ? "toolkit.usb.confirmFullFormat" : "toolkit.usb.confirmQuickFormat");
      const typed = letterConfirm.value.trim().toUpperCase();
      confirmButton.disabled = !backup.checked || (full && typed !== letter && typed !== letter + ":");
      const name = labelInput.value.trim();
      const fs = filesystemSelect.value;
      const invalidLabel = name.length > (fs === "NTFS" ? 32 : 11)
        || (fs !== "NTFS" && /[\x00-\x1f"*/:<>?\\|]/.test(name))
        || (fs === "FAT32" && /[+,.;=\[\]]/.test(name));
      labelInput.setCustomValidity(invalidLabel ? t("toolkit.usb.formatInvalidLabel") : "");
      filesystemHint.textContent = t(`toolkit.usb.filesystemHint.${filesystemSelect.value}`);
      dialog.querySelectorAll(".format-mode-card").forEach((card) => {
        card.classList.toggle("is-selected", card.querySelector("input").checked);
      });
    };
    form.addEventListener("input", update);
    form.addEventListener("change", update);
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      update();
      if (settled || confirmButton.disabled || !form.reportValidity()) return;
      settled = true;
      resolve({
        filesystem: filesystemSelect.value,
        label: labelInput.value.trim(),
        full: selectedMode() === "full",
      });
      dialog.close();
    });
    dialog.querySelector(".format-cancel").addEventListener("click", () => dialog.close());
    dialog.addEventListener("close", () => {
      if (!settled) resolve(null);
      dialog.remove();
    });
    update();
    dialog.showModal();
  });
}

function openBluetoothRemoveDialog(deviceName) {
  return new Promise((resolve) => {
    const dialog = document.createElement("dialog");
    dialog.className = "format-dialog";
    dialog.setAttribute("aria-labelledby", "bluetooth-remove-title");
    dialog.innerHTML = `
      <form class="format-dialog-form">
        <div class="format-dialog-header">
          <span class="format-warning-icon" aria-hidden="true">!</span>
          <div>
            <h2 id="bluetooth-remove-title">${escapeHtml(t("toolkit.bluetooth.removeConfirmTitle", { name: deviceName }))}</h2>
            <p>${escapeHtml(t("toolkit.bluetooth.removeConfirmSummary"))}</p>
            <div class="format-target-summary">${escapeHtml(deviceName)}</div>
          </div>
        </div>
        <div class="format-danger-notice">${escapeHtml(t("toolkit.bluetooth.removeConfirmRisk"))}</div>
        <p class="result-muted">${escapeHtml(t("toolkit.bluetooth.removeConfirmHint"))}</p>
        <div class="format-dialog-actions">
          <button type="button" class="btn btn-default bluetooth-remove-cancel">${escapeHtml(t("toolkit.bluetooth.removeCancel"))}</button>
          <button type="submit" class="btn btn-danger">${escapeHtml(t("toolkit.bluetooth.removeConfirm"))}</button>
        </div>
      </form>`;
    document.body.appendChild(dialog);
    let settled = false;
    const finish = (confirmed) => {
      if (settled) return;
      settled = true;
      resolve(confirmed);
      dialog.close();
    };
    dialog.querySelector("form").addEventListener("submit", (event) => {
      event.preventDefault();
      finish(true);
    });
    dialog.querySelector(".bluetooth-remove-cancel").addEventListener("click", () => finish(false));
    dialog.addEventListener("close", () => {
      if (!settled) resolve(false);
      dialog.remove();
    });
    dialog.showModal();
  });
}

function usbFormatErrorMessage(error) {
  const raw = rawErrorText(error).toLowerCase();
  if (raw.includes("usb_format:outcome_unknown")) return t("toolkit.usb.outcomeUnknown");
  if (raw.includes("not_usb_storage")) return t("toolkit.usb.formatNotUsb");
  if (raw.includes("system_volume_forbidden")) return t("toolkit.usb.formatSystemBlocked");
  if (raw.includes("volume_not_found")) return userErrorMessage(error, "toolkit.usb.formatVolumeMissing");
  if (raw.includes("volume_changed")) return t("toolkit.usb.formatVolumeMissing");
  if (raw.includes("invalid_volume_label") || raw.includes("invalid label")) return t("toolkit.usb.formatInvalidLabel");
  if (raw.includes("usb_format:verification_")) return t("toolkit.usb.formatVerificationFailed");
  return userErrorMessage(error, "toolkit.usb.formatFailed");
}

// Discard pending scans and stale action buttons when Windows may still
// be working. A later, explicit scan supplies a new set of targets.
function showUsbUnconfirmed(error) {
  const raw = rawErrorText(error);
  const unconfirmed = /usb_(format|eject):outcome_unknown|usb_format:verification_/.test(raw);
  if (!unconfirmed && !uncertainUsbScope.test(raw)
      && !/usb_(open|eject|processes):target_changed|usb_format:volume_not_found/.test(raw)) return false;
  ++usbRequestId;
  const message = unconfirmed ? t("toolkit.usb.outcomeUnknown") : userErrorMessage(error);
  setPanel($("usb-result"), "warn", renderOperationError(error, "usb", "errors.detectionFailed", message));
  return true;
}

const pendingUsbHints = new WeakMap();

async function refreshUsbProcessHints(listEl, letter, expectedVolumeId) {
  if (!listEl?.isConnected || !expectedVolumeId) return;
  const request = {};
  pendingUsbHints.set(listEl, request);
  listEl.innerHTML = `<li class="result-muted">${escapeHtml(t("toolkit.loading"))}</li>`;
  let html;
  try {
    const rows = await invoke("usb_locking_processes", { driveLetter: `${letter}:`, expectedVolumeId });
    if (rows.some((row) => row.drive_letter?.toUpperCase() !== letter
        || row.volume_id?.toLowerCase() !== expectedVolumeId.toLowerCase())) {
      throw new Error("usb_processes:target_changed");
    }
    html = renderUsbProcessHints(rows);
  } catch (err) {
    if (!listEl.isConnected || pendingUsbHints.get(listEl) !== request) return;
    if (/usb_(processes|close):target_changed/.test(rawErrorText(err))) {
      pendingUsbHints.delete(listEl);
      showUsbUnconfirmed("usb_processes:target_changed");
      return;
    }
    html = `<li>${renderOperationError(err, "usb_locking_processes", "toolkit.usb.usageCheckFailed")}</li>`;
  }
  if (listEl.isConnected && pendingUsbHints.get(listEl) === request) {
    pendingUsbHints.delete(listEl);
    listEl.innerHTML = html;
  }
}

function renderUsbBlockers(result) {
  if (!result) return "";
  if (result.blocker_scan_failed) {
    const warning = `<li class="result-msg warn">${escapeHtml(t("toolkit.usb.usageCheckFailed"))}</li>`;
    return warning + (result.blockers?.length ? renderUsbProcessHints(result.blockers) : "");
  }
  return result.status === "busy" || ["pending_close", "windows_app", "windows_service", "outstanding_open"].includes(result.veto_type)
    ? renderUsbProcessHints(result.blockers)
    : "";
}

function renderUsbProcessHints(processes) {
  if (!processes?.length) {
    return `<li class="result-muted">${escapeHtml(t("toolkit.usb.noRelatedProcesses"))}</li>`;
  }
  return [
    `<li class="result-msg warn">${escapeHtml(t("toolkit.usb.relatedProcessesHint"))}</li>`,
    ...processes.map(
      (process) =>
        `<li class="lock-row"><span><strong>${escapeHtml(process.name)}</strong> · ${escapeHtml(process.drive_letter)}:<span class="advanced-only advanced-inline"> · PID ${process.pid}</span>${process.path ? `<small class="advanced-only mono">${escapeHtml(process.path)}</small>` : ""}</span>${process.can_close && process.started_at && process.volume_id && process.drive_letter ? `<button type="button" class="btn btn-default btn-sm btn-usb-close-process" data-started-at="${escapeHtml(process.started_at)}" data-pid="${process.pid}" data-process="${escapeHtml(process.name)}" data-volume-id="${escapeHtml(process.volume_id)}" data-letter="${escapeHtml(process.drive_letter)}">${escapeHtml(t("toolkit.usb.requestClose"))}</button>` : `<span class="result-muted">${escapeHtml(t("toolkit.usb.manualOnly"))}</span>`}</li>`,
    ),
  ].join("");
}

function usbEjectFailureMessage(result) {
  if (result.status === "busy") return t("toolkit.usb.ejectBusy");
  if (result.status === "permission_required") return t("toolkit.usb.ejectPermission");
  if (result.status === "vetoed") {
    const key = `toolkit.usb.veto.${result.veto_type || "unknown"}`;
    const reason = t(key);
    const rawName = result.veto_name || "";
    if (/virtual[ _-]?cd|usbstor\\cdrom/i.test(rawName)) {
      return t("toolkit.usb.ejectVirtualOpticalBlocked", { reason });
    }
    const name = /[\\&]/.test(rawName)
      ? t("toolkit.usb.veto.deviceComponent")
      : rawName || t("toolkit.usb.veto.unknownSource");
    return t("toolkit.usb.ejectVetoed", {
      reason: reason === key ? t("toolkit.usb.veto.unknown") : reason,
      name,
    });
  }
  const stageKey = `toolkit.usb.stage.${result.stage || "pnp"}`;
  const stage = t(stageKey);
  return t("toolkit.usb.ejectFailed", {
    stage: stage === stageKey ? t("toolkit.usb.stage.pnp") : stage,
  });
}

export function formatBluetoothIssue(issue) {
  if (!issue?.id) return "";
  const key = `toolkit.bluetooth.issue.${issue.id}`;
  const text = t(key, {
    name: issue.name ?? "—",
    state: issue.state ?? "—",
    code: issue.code ?? "—",
    adapter: t("terms.bluetoothAdapter"),
    service: t("terms.bluetoothSupportService"),
  });
  return text !== key ? text : t("toolkit.bluetooth.issue.unknown");
}

let latestBluetoothReport = null;
let bluetoothRequestId = 0;

async function refreshBluetooth(repair = null, showProgress = false) {
  const request = ++bluetoothRequestId;
  latestBluetoothReport = null;
  const panel = $("bluetooth-result");
  if (showProgress) setPanel(panel, "loading", `<p class="result-empty">${escapeHtml(t("toolkit.loading"))}</p>`);
  try {
    const report = await invoke("check_bluetooth");
    if (request !== bluetoothRequestId) return null;
    renderBluetoothReport(report, repair);
    return report;
  } catch (error) {
    if (request === bluetoothRequestId) setPanel(panel, "warn", renderOperationError(error, "check_bluetooth"));
    return null;
  }
}

export function renderBluetoothReport(ev, repair = null) {
  ++bluetoothRequestId;
  latestBluetoothReport = ev;
  const el = $("bluetooth-result");
  const issueIds = new Set((ev.issues ?? []).map((issue) => issue.id));
  const state = issueIds.has("no_radio") ? "crit" : ev.healthy ? "ok" : "warn";
  const issues = renderList(
    (ev.issues ?? []).map(formatBluetoothIssue),
    t("toolkit.bluetooth.noIssues"),
  );
  const technicalIssues = renderList(
    (ev.issues ?? []).map((issue) =>
      [issue.id, issue.name, issue.state, issue.code != null ? `Code ${issue.code}` : ""]
        .filter(Boolean)
        .join(" · "),
    ),
    t("toolkit.bluetooth.noIssues"),
  );
  const devices = (ev.devices ?? [])
    .map((d) => {
      const connectionKnown = typeof d.connected === "boolean";
      const statusBadge = d.connected === true ? "ok" : d.connected === false ? "warn" : "neutral";
      const connectionText = connectionKnown
        ? t(d.connected ? "toolkit.bluetooth.connected" : "toolkit.bluetooth.disconnected")
        : t("toolkit.unknown");
      const batteryPercent = Number.isInteger(d.battery_percent) && d.battery_percent >= 0 && d.battery_percent <= 100
        ? d.battery_percent
        : null;
      const battery = d.connected === true && batteryPercent !== null && d.battery_state === "live"
        ? `<span class="result-badge result-badge-${batteryPercent <= 20 ? "warn" : "ok"}">${escapeHtml(t("toolkit.bluetooth.battery", { percent: batteryPercent }))}</span>`
        : "";
      const batteryState = d.connected !== false && d.battery_state === "refreshing"
        ? t("toolkit.bluetooth.batteryRefreshing")
        : d.connected !== false && d.battery_state === "unavailable"
          ? t("toolkit.bluetooth.batteryUnavailable")
          : "";
      const batteryStateBadge = batteryState
        ? `<span class="result-badge result-badge-${d.battery_state === "live" ? "ok" : "neutral"}">${escapeHtml(batteryState)}</span>`
        : "";
      return `
      <li class="device-row toolkit-device-row bt-device-row" data-instance="${escapeHtml(d.instance_id)}">
        <div class="toolkit-device-info">
          <div class="device-name">${escapeHtml(d.name)}</div>
          <div class="result-muted mono advanced-only">${escapeHtml(d.instance_id)} · ${escapeHtml(d.status)}</div>
        </div>
        <div class="toolkit-device-actions">
          ${battery}
          ${batteryStateBadge}
          <span class="result-badge result-badge-${statusBadge}">${escapeHtml(connectionText)}</span>
            ${ev.instance_actions && d.instance_id ? `<button type="button" class="btn btn-default btn-sm btn-bt-reconnect" data-id="${escapeHtml(d.instance_id)}">${escapeHtml(t("toolkit.bluetooth.reconnect"))}</button>
            <button type="button" class="btn btn-subtle btn-sm btn-bt-remove" data-id="${escapeHtml(d.instance_id)}" data-name="${escapeHtml(d.name)}">${escapeHtml(t("toolkit.bluetooth.remove"))}</button>` : ""}
        </div>
      </li>`;
    })
    .join("");
  const adapters = (ev.adapters ?? []).length
    ? ev.adapters.join(" · ")
    : t("toolkit.bluetooth.radioCount", { n: ev.adapter_count ?? 0 });

  let guide = renderGuidance("ok", "toolkit.bluetooth.guide.okTitle", "toolkit.bluetooth.guide.okSummary");
  if (issueIds.has("no_radio")) {
    guide = renderGuidance("crit", "toolkit.bluetooth.guide.noRadioTitle", "toolkit.bluetooth.guide.noRadioSummary", ["toolkit.bluetooth.guide.noRadioStep1", "toolkit.bluetooth.guide.noRadioStep2", "toolkit.bluetooth.guide.noRadioStep3"]);
  } else if (!ev.healthy) {
    guide = renderGuidance("warn", "toolkit.bluetooth.guide.problemTitle", "toolkit.bluetooth.guide.problemSummary", ["toolkit.bluetooth.guide.problemStep1", "toolkit.bluetooth.guide.problemStep2"]);
  }

  setPanel(
    el,
    state,
    `
    ${guide}
    <div class="result-head">
      <span class="result-badge result-badge-${state}">${escapeHtml(ev.healthy ? t("toolkit.ok") : t("toolkit.warn"))}</span>
      <span class="result-time">${formatTime(ev.timestamp)}</span>
      ${!ev.instance_actions ? `<button type="button" class="btn btn-default btn-sm btn-bt-settings">Windows ${escapeHtml(t("nav.settings"))} · ${escapeHtml(t("nav.bluetooth"))}</button>` : ""}
    </div>
    <div class="result-row advanced-only"><span class="result-label">${escapeHtml(t("terms.bluetoothSupportService"))}</span><span class="result-value">${escapeHtml(formatServiceState(ev.bthserv_state))}</span></div>
    <div class="result-row advanced-only"><span class="result-label">${escapeHtml(t("terms.bluetoothAdapter"))}</span><span class="result-value">${escapeHtml(adapters)}</span></div>
    <div class="result-section">
      <div class="result-section-title">${escapeHtml(t("toolkit.bluetooth.devicesTitle"))}</div>
      <ul class="device-list">${devices || `<li class="result-muted">${escapeHtml(t("toolkit.bluetooth.noDevices"))}</li>`}</ul>
    </div>
    <div class="result-section">
      <div class="result-section-title">${escapeHtml(t("toolkit.bluetooth.issues"))}</div>
      ${issues}
    </div>
    <details class="technical-details advanced-only">
      <summary>${escapeHtml(t("toolkit.technicalDetails"))}</summary>
      ${technicalIssues}
    </details>
  `,
  );
  if (repair) el.insertAdjacentHTML("beforeend", renderRepairBlock(repair, !ev.healthy));
  if (ev.devices?.some((device) => device.battery_state === "refreshing")) {
    finishBluetoothScan(ev, repair);
  }
}

async function finishBluetoothScan(initial, repair) {
  try {
    const report = await invoke("check_bluetooth_live");
    if (report.devices?.some((device) => device.battery_state === "refreshing")) {
      throw new Error("Bluetooth live query returned an incomplete result");
    }
    if (latestBluetoothReport === initial) renderBluetoothReport(report, repair);
  } catch (error) {
    if (latestBluetoothReport !== initial) return;
    renderBluetoothReport({
      ...initial,
      devices: initial.devices.map((device) => device.battery_state === "refreshing"
        ? { ...device, connected: null, battery_percent: null, battery_state: "unavailable" }
        : device),
    }, repair);
    $("bluetooth-result").insertAdjacentHTML("beforeend", renderOperationError(error, "check_bluetooth_live"));
  }
}

function formatDeviceProblem(problem) {
  const reasonKey = `toolkit.devices.reason.${problem.reason_id}`;
  const reason = t(reasonKey);
  return reason === reasonKey ? t("toolkit.devices.reason.other") : reason;
}

function driverActionLabel(actionId) {
  const key = `toolkit.devices.action.${actionId}`;
  const label = t(key);
  return label === key ? actionId : label;
}

function renderDriverEvidence(driver) {
  if (!driver) return `<div class="result-muted advanced-only">${escapeHtml(t("toolkit.devices.driverEvidenceUnavailable"))}</div>`;
  const values = [driver.provider, driver.version, driver.inf_name].filter(Boolean);
  return values.length
    ? `<div class="result-muted mono advanced-only">${escapeHtml(values.join(" | "))}</div>`
    : `<div class="result-muted advanced-only">${escapeHtml(t("toolkit.devices.driverEvidenceUnavailable"))}</div>`;
}

function confirmDriverAction(problem, actionId) {
  return new Promise((resolve) => {
    const dialog = document.createElement("dialog");
    dialog.className = "format-dialog";
    dialog.innerHTML = `
      <form class="format-dialog-form">
        <div class="format-dialog-header">
          <h2>${escapeHtml(t("toolkit.devices.confirmTitle"))}</h2>
          <p>${escapeHtml(t("toolkit.devices.confirmMessage", { action: driverActionLabel(actionId), name: problem.name }))}</p>
        </div>
        <div class="format-warning">${escapeHtml(t(`toolkit.devices.risk.${actionId}`))}</div>
        <div class="format-dialog-actions">
          <button type="button" class="btn driver-action-cancel">${escapeHtml(t("toolkit.devices.cancel"))}</button>
          <button type="submit" class="btn btn-accent">${escapeHtml(t("toolkit.devices.confirmRun"))}</button>
        </div>
      </form>`;
    document.body.appendChild(dialog);
    let settled = false;
    const finish = (confirmed) => {
      if (settled) return;
      settled = true;
      resolve(confirmed);
      dialog.close();
    };
    dialog.querySelector("form").addEventListener("submit", (event) => {
      event.preventDefault();
      finish(true);
    });
    dialog.querySelector(".driver-action-cancel").addEventListener("click", () => finish(false));
    dialog.addEventListener("close", () => {
      if (!settled) resolve(false);
      dialog.remove();
    });
    dialog.showModal();
  });
}

function renderDriverRepairResult(result) {
  const key = result.needs_admin
    ? "needsAdmin"
    : result.verified
      ? "verified"
      : !result.command_succeeded
        ? "commandFailed"
        : !result.device_present
          ? "deviceMissing"
          : "stillFaulty";
  const state = result.verified ? "ok" : "warn";
  const code = result.after_code ?? "-";
  return `<p class="repair-verdict ${state}">${escapeHtml(t(`toolkit.devices.result.${key}`, { code }))}</p>
    ${result.reboot_required ? `<p class="result-muted">${escapeHtml(t("toolkit.devices.result.reboot"))}</p>` : ""}
    ${result.details ? `<details class="technical-details advanced-only"><summary>${escapeHtml(t("toolkit.technicalDetails"))}</summary><pre class="technical-error mono">${escapeHtml(result.details)}</pre></details>` : ""}`;
}

export function renderDevicesReport(report) {
  const el = $("devices-result");
  const missingEssential = report.network_missing || report.display_missing;
  const hasProblems = Boolean(report.problems?.length);
  const state = missingEssential ? "crit" : hasProblems || report.unknown_status_count ? "warn" : "ok";
  const guide = missingEssential
    ? renderGuidance("crit", "toolkit.devices.guide.missingTitle", "toolkit.devices.guide.missingSummary", ["toolkit.devices.guide.missingStep1", "toolkit.devices.guide.missingStep2", "toolkit.devices.guide.missingStep3"])
    : hasProblems
      ? renderGuidance("warn", "toolkit.devices.guide.problemTitle", "toolkit.devices.guide.problemSummary", ["toolkit.devices.guide.problemStep1", "toolkit.devices.guide.problemStep2"])
      : report.unknown_status_count
        ? renderGuidance("warn", "toolkit.unknown", "errors.detectionFailed")
        : renderGuidance("ok", "toolkit.devices.guide.okTitle", "toolkit.devices.guide.okSummary");
  const classes = (report.classes ?? [])
    .map((item) => `<div class="device-class-tile">
      <span>${escapeHtml(t(`toolkit.devices.class.${item.id}`))}</span>
      <strong>${escapeHtml(String(item.count ?? 0))}</strong>
    </div>`)
    .join("");
  const problems = (report.problems ?? [])
    .map((problem) => `<li class="device-row toolkit-device-row" data-device-id="${escapeHtml(problem.device_id)}">
      <div class="toolkit-device-info">
        <div class="device-name">${escapeHtml(isGenericHardwareName(problem.name) ? t("events.unknownDevice") : problem.name)}</div>
        <div class="result-muted">${escapeHtml(formatDeviceProblem(problem))}</div>
        ${renderDriverEvidence(problem.driver)}
        <div class="result-muted mono advanced-only">${escapeHtml(problem.device_id)}</div>
        <div class="driver-repair-result" aria-live="polite"></div>
      </div>
      <div class="toolkit-device-actions">
        <span class="result-badge result-badge-warn">${escapeHtml(t(`toolkit.devices.class.${problem.class_id}`))}<span class="advanced-only advanced-inline"> · Code ${problem.error_code}</span></span>
        ${(problem.available_actions ?? []).map((actionId) => `<button type="button" class="btn btn-sm btn-device-driver-action" data-action="${escapeHtml(actionId)}">${escapeHtml(driverActionLabel(actionId))}</button>`).join("")}
      </div>
    </li>`)
    .join("");

  setPanel(el, state, `
    ${guide}
    <div class="device-class-grid">${classes}</div>
    <div class="result-section">
      <div class="result-section-title">${escapeHtml(t("toolkit.devices.problemsTitle"))}</div>
      <ul class="device-list">${problems || `<li class="result-muted">${escapeHtml(t(report.unknown_status_count ? "toolkit.unknown" : "toolkit.devices.noProblems"))}</li>`}</ul>
      ${report.unknown_status_count ? `<p class="result-msg warn">${escapeHtml(t("toolkit.unknown"))} · ${report.unknown_status_count}</p>` : ""}
    </div>
  `);
}

let portReportCache = null;
let portSortMode = "port";

const PORT_SORT = {
  port: (a, b) => a.port - b.port || a.sort_priority - b.sort_priority,
  category: (a, b) => a.sort_priority - b.sort_priority || a.port - b.port,
  releasable: (a, b) => Number(b.can_release) - Number(a.can_release) || a.sort_priority - b.sort_priority || a.port - b.port,
};

export function sortPortEntries(entries, mode = portSortMode) {
  const fn = PORT_SORT[mode] ?? PORT_SORT.port;
  return [...entries].sort(fn);
}

export function clearPortScan() {
  portReportCache = null;
  $("btn-release-all-ports").disabled = true;
  $("excluded-ranges").replaceChildren();
}

export function currentPortScan() {
  return portReportCache;
}

export function renderPortScan(report) {
  portReportCache = report;
  const rangesEl = $("excluded-ranges");
  if (report.excluded_error) {
    rangesEl.innerHTML = `<div class="reserved-title">${escapeHtml(t("ports.reservedTitle"))}</div>${renderOperationError(report.excluded_error, "scan_ports")}`;
  } else if (report.excluded_ranges?.length) {
    const chips = report.excluded_ranges
      .map((r) => `<span class="reserved-chip">${r.start}–${r.end}</span>`)
      .join("");
    rangesEl.innerHTML = `<div class="reserved-title">${escapeHtml(t("ports.reservedTitle"))}</div><div class="reserved-chips">${chips}</div>`;
  } else {
    rangesEl.innerHTML = "";
  }

  const sorted = sortPortEntries(report.entries ?? []);
  const list = $("port-list");
  if (!sorted.length) {
    list.innerHTML = `<li class="empty-state">${escapeHtml(t("ports.noListeners"))}</li>`;
  } else {
    list.innerHTML = sorted.map((e) => renderPortRow(e, Boolean(report.scan_id && !report.excluded_error))).join("");
  }

  const btn = $("btn-release-all-ports");
  const n = report.releasable_count ?? 0;
  btn.disabled = n === 0 || !report.scan_id || Boolean(report.excluded_error);
  btn.textContent = n > 0 ? t("ports.releaseAllN", { n }) : t("ports.releaseAll");
}

function renderPortRow(entry, verifiedScan) {
  const pid = entry.pid ?? "—";
  const proc = entry.process_name ?? "—";
  const categoryLabel = t(`ports.category.${entry.category}`);
  const messageText = entry.message_id === "releasable"
    ? t("ports.confirmWarning")
    : t(`ports.message.${entry.message_id}`, { state: entry.message });
  let releaseBtn = "";
  if (verifiedScan && entry.can_terminate && entry.pid && entry.process_name) {
    releaseBtn = `<button class="btn btn-default btn-sm btn-port-release" data-pid="${entry.pid}" data-process="${escapeHtml(entry.process_name)}" data-port="${entry.port}" type="button">${escapeHtml(t("ports.releaseOne"))}</button>`;
  }
  return `
    <li class="port-row" data-sort="${entry.sort_priority}">
      <span class="port-num">${entry.port}</span>
      <div class="port-info">
        <span class="port-badge port-badge-${entry.category}">${escapeHtml(categoryLabel)}</span>
        <div class="port-meta">${escapeHtml(proc)}<span class="advanced-only advanced-inline"> · ${escapeHtml(entry.state)} · PID ${pid}</span></div>
        <div class="port-msg">${escapeHtml(messageText)}</div>
      </div>
      <div class="port-actions">${releaseBtn}</div>
    </li>`;
}

const FULL_SCAN_CHECKS = [
  ["network", "diagnose_network"],
  ["audio", "diagnose_audio"],
  ["usb", "diagnose_usb"],
  ["bluetooth", "check_bluetooth"],
  ["devices", "diagnose_devices"],
];

let activeFullScan = null;
let fullScanRequestId = 0;

function summarizeFullScanItem(id, command, scanItem) {
  if (!scanItem) {
    return {
      id,
      state: "pending",
      detail: t("overview.fullScanning"),
      technical: "",
    };
  }
  if (scanItem.error || !scanItem.result) {
    return {
      id,
      state: "warn",
      detail: t("overview.checkFailed"),
      technical: `${command} · ${rawErrorText(scanItem.error ?? "missing scan result")}`,
    };
  }

  const report = scanItem.result;
  if (id === "network") {
    if (networkAdapterCount(report) === 0) return { id, state: "crit", detail: t("overview.health.networkMissing") };
    if (report.network_connected === false) return { id, state: "crit", detail: t("overview.health.networkDisconnected") };
    if (report.internet_reachable === false) return { id, state: "warn", detail: t("overview.health.internetUnavailable") };
    if (report.network_connected == null || report.internet_reachable == null || !report.services || report.adapter_error || report.service_error || report.vpn_error || !report.vpn) return { id, state: "warn", detail: t("overview.health.connectivityUnknown") };
    if (report.services.issues?.length) return { id, state: "warn", detail: t("overview.health.networkIssue") };
  } else if (id === "audio") {
    const issue = audioIssue(report);
    if (issue) return { id, state: issue === "overview.health.audioMissing" ? "crit" : "warn", detail: t(issue) };
  } else if (id === "usb") {
    const issue = usbIssue(report);
    if (issue) return { id, state: "warn", detail: t(issue) };
  } else if (id === "bluetooth") {
    if ((report.issues ?? []).some((issue) => issue.id === "no_radio")) return { id, state: "crit", detail: t("overview.health.bluetoothMissing") };
    if (!report.healthy) return { id, state: "warn", detail: t("overview.health.bluetoothIssue") };
  } else if (id === "devices") {
    if (report.network_missing || report.display_missing) return { id, state: "crit", detail: t("overview.health.devicesMissing") };
    if (report.problems?.length) return { id, state: "warn", detail: t("overview.health.devicesIssue", { n: report.problems.length }) };
    if (report.unknown_status_count) return { id, state: "warn", detail: t("overview.checkFailed") };
  }
  return {
    id,
    state: "ok",
    detail: t("overview.health.ok"),
    technical: formatDuration(scanItem.duration_ms),
  };
}

function renderFullScanOverview(el, scanItems) {
  const items = FULL_SCAN_CHECKS.map(([id, command]) => summarizeFullScanItem(id, command, scanItems[id]));
  const completed = items.filter((item) => item.state !== "pending").length;
  const pending = completed < items.length;
  const hasCritical = items.some((item) => item.state === "crit");
  const hasWarning = items.some((item) => item.state === "warn");
  const overall = hasCritical ? "crit" : hasWarning ? "warn" : "ok";
  const headline = pending
    ? t("overview.fullScanning")
    : t(`overview.healthOverall.${overall}`);
  const badge = pending
    ? `<span class="result-badge">${completed}/${items.length}</span>`
    : `<span class="result-badge result-badge-${overall}">${escapeHtml(t(`toolkit.verdict.${overall}`))}</span>`;
  el.innerHTML = `<div class="health-overview-head">
    <div><span>${escapeHtml(t("overview.healthTitle"))}</span><strong>${escapeHtml(headline)}</strong></div>
    ${badge}
  </div><div class="health-grid">${items.map((item) => `<div class="health-item">
    <span class="health-dot health-dot-${item.state}"></span>
    <div><strong>${escapeHtml(t(`nav.${item.id}`))}</strong><small>${escapeHtml(item.detail)}</small>${item.technical ? `<small class="advanced-only mono">${escapeHtml(item.technical)}</small>` : ""}</div>
  </div>`).join("")}</div>`;
}

export function applyFullScanProgress(progress) {
  if (!activeFullScan || !progress?.id || !progress.item) return;
  if (activeFullScan.requestId !== progress.request_id) return;
  activeFullScan.items[progress.id] = progress.item;
  renderFullScanOverview(activeFullScan.element, activeFullScan.items);
}

export function bindToolkitHandlers({ showToast }) {
  $("btn-full-scan")?.addEventListener("click", (event) => {
    runButtonTask(event.currentTarget, async () => {
      const el = $("health-overview");
      if (!el) {
        showToast(t("overview.checkFailed"), true);
        return;
      }
      el.classList.remove("hidden");
      const requestId = ++fullScanRequestId;
      activeFullScan = { element: el, requestId, items: {} };
      renderFullScanOverview(el, activeFullScan.items);
      let fullScan;
      try {
        fullScan = await invoke("full_scan", { requestId });
      } catch (error) {
        activeFullScan = null;
        el.innerHTML = `<div class="health-scan-progress">${renderOperationError(error, "full_scan")}</div>`;
        showToast(t("overview.checkFailed"), true);
        return;
      }
      const scanItems = fullScan?.items ?? {};
      renderFullScanOverview(el, scanItems);
      activeFullScan = null;
    });
  });

  document.body.addEventListener("input", (e) => {
    const slider = e.target.closest?.(".audio-volume-slider");
    if (!slider) return;
    const output = slider.parentElement?.querySelector(".audio-volume-value");
    if (output) output.textContent = `${slider.value}%`;
  });

  document.body.addEventListener("change", async (e) => {
    const slider = e.target.closest?.(".audio-volume-slider");
    if (slider) return commitAudioLevel(slider, showToast);

    const audioMode = e.target.closest?.(".audio-exclusive-toggle");
    if (audioMode) {
      const row = audioMode.closest(".audio-device-row");
      const allow = row?.querySelector('[data-setting="allow"]');
      const priority = row?.querySelector('[data-setting="priority"]');
      if (!allow || !priority || !audioMode.isConnected || audioMode.disabled) return;
      if (!allow.checked) priority.checked = false;
      allow.disabled = true;
      priority.disabled = true;
      priority.closest(".audio-option")?.classList.toggle("is-disabled", !allow.checked);
      const mode = allow.checked ? (priority.checked ? "exclusive_priority" : "exclusive") : "shared";
      try {
        await invoke("set_audio_mode", {
          deviceId: audioMode.dataset.id,
          kind: audioMode.dataset.kind || "playback",
          mode,
        });
        showToast(t("toast.audioMode"), false);
      } catch (err) {
        const friendly = formatAudioModeError(err);
        const message = document.documentElement.classList.contains("show-advanced")
          ? `${friendly} ${t("errors.rawDetail")}: ${rawErrorText(err).slice(0, 280)}`
          : friendly;
        console.error("[ZeroTick:set_audio_mode]", err);
        showToast(message, true);
      }
      await refreshAudioDefaults(false);
      if (audioMode.isConnected) {
        allow.disabled = false;
        priority.disabled = !allow.checked;
      }
    }
  });

  document.body.addEventListener("click", async (e) => {
    const step = e.target.closest(".btn-audio-step");
    if (step) return stepAudioVolume(step, showToast);
    const audioMute = e.target.closest(".btn-audio-mute");
    if (audioMute) {
      if (audioMute.disabled || !audioMute.isConnected) return;
      audioMute.disabled = true;
      try {
        await invoke("set_audio_mute", {
          deviceId: audioMute.dataset.id,
          muted: audioMute.dataset.muted !== "true",
        });
      } catch (err) {
        notifyOperationError(showToast, err, "set_audio_mute");
      }
      await refreshAudioDefaults(false);
      if (audioMute.isConnected) audioMute.disabled = false;
      return;
    }

    const audioDefault = e.target.closest(".btn-audio-default");
    if (audioDefault) {
      await runButtonTask(audioDefault, async () => {
        if (!audioDefault.isConnected) return;
        ++audioRequestId;
        const kind = audioDefault.dataset.kind || "playback";
        try {
          await invoke("set_default_audio_device", { deviceId: audioDefault.dataset.id, kind });
          showToast(t(kind === "capture" ? "toast.audioInputDefault" : "toast.audioDefault"), false);
        } catch (err) {
          notifyOperationError(showToast, err, "set_default_audio_device", "toolkit.audio.switchUnconfirmed");
        }
        // The two Windows roles can change independently. Recheck the actual
        // defaults even after a rejection, without losing the original error.
        await refreshAudioDefaults(false);
      });
      return;
    }

    const usbLock = e.target.closest(".btn-usb-scan-lock");
    if (usbLock) {
      const letter = usbLock.dataset.letter;
      const listEl = $(`usb-locks-${letter}`);
      const expectedVolumeId = usbTargets.get(usbLock)?.get(letter);
      if (expectedVolumeId && listEl) {
        await runButtonTask(usbLock, () => refreshUsbProcessHints(listEl, letter, expectedVolumeId));
      }
      return;
    }

    const usbUnlock = e.target.closest(".btn-usb-unlock");
    if (usbUnlock) {
      const letter = usbUnlock.dataset.letter;
      const expectedVolumeId = usbTargets.get(usbUnlock)?.get(letter);
      if (!expectedVolumeId || !usbUnlock.isConnected || usbUnlock.disabled) return;
      try {
        await invoke("usb_open_volume", { driveLetter: `${letter}:`, expectedVolumeId });
        showToast(t("toolkit.usb.unlockOpened", { letter }), false);
      } catch (err) {
        showUsbUnconfirmed(err);
        notifyOperationError(showToast, err, "usb_open_volume");
      }
      return;
    }

    const usbCloseProcess = e.target.closest(".btn-usb-close-process");
    if (usbCloseProcess) {
      const letter = usbCloseProcess.dataset.letter;
      const expectedVolumeId = usbCloseProcess.dataset.volumeId;
      if (!letter || !expectedVolumeId || !usbCloseProcess.isConnected || usbCloseProcess.disabled) return;
      usbCloseProcess.disabled = true;
      try {
        const result = await invoke("usb_close_process", {
          pid: Number(usbCloseProcess.dataset.pid),
          driveLetter: `${letter}:`,
          expectedVolumeId,
          expectedProcessName: usbCloseProcess.dataset.process,
          expectedStartedAt: usbCloseProcess.dataset.startedAt,
        });
        showToast(t(`toolkit.usb.closeResult.${result.status}`), result.status !== "requested");
        await new Promise((resolve) => window.setTimeout(resolve, 500));
        if (usbCloseProcess.isConnected) {
          await refreshUsbProcessHints(usbCloseProcess.closest("ul"), letter, expectedVolumeId);
        }
      } catch (err) {
        showUsbUnconfirmed(err);
        notifyOperationError(showToast, err, "usb_close_process");
        if (usbCloseProcess.isConnected && /usb_close:(target_changed|process_query_empty|not_related_to_volume)/.test(rawErrorText(err))) {
          await refreshUsbProcessHints(usbCloseProcess.closest("ul"), letter, expectedVolumeId);
        }
      } finally {
        if (usbCloseProcess.isConnected) usbCloseProcess.disabled = false;
      }
      return;
    }

    const usbFormat = e.target.closest(".btn-usb-format");
    if (usbFormat) {
      runButtonTask(usbFormat, async () => {
        const label = usbFormat.textContent;
        const letter = usbFormat.dataset.letter;
        const expectedVolumeId = usbTargets.get(usbFormat)?.get(letter);
        const snapshot = usbFormatTargets.get(usbFormat);
        if (!expectedVolumeId || !snapshot || !usbFormat.isConnected) return;
        const config = await openUsbFormatDialog({
          letter,
          label: usbFormat.dataset.label || "",
          filesystem: usbFormat.dataset.filesystem || "",
          size: usbFormat.dataset.size || "0.0",
        });
        if (!config || !usbFormat.isConnected || usbFormatTargets.get(usbFormat) !== snapshot
            || usbFormat.dataset.letter !== letter) return;
        const listEl = $(`usb-locks-${letter}`);
        pendingUsbHints.delete(listEl);
        const progressText = t(config.full ? "toolkit.usb.formattingFull" : "toolkit.usb.formattingQuick", { letter });
        usbFormat.textContent = progressText;
        if (listEl) listEl.innerHTML = `<li class="result-msg warn">${escapeHtml(progressText)}</li>`;
        try {
          await invoke("usb_format_volume", {
            driveLetter: `${letter}:`,
            expectedVolumeId,
            snapshot,
            filesystem: config.filesystem,
            label: config.label,
            full: config.full,
          });
          showToast(t("toolkit.usb.formatComplete", { letter }), false);
          await refreshUsbAfterAction(showToast);
        } catch (err) {
          showUsbUnconfirmed(err);
          const friendly = usbFormatErrorMessage(err);
          console.error("[ZeroTick:usb_format_volume]", err);
          if (listEl) listEl.innerHTML = `<li>${renderOperationError(err, "usb_format_volume", "toolkit.usb.formatFailed", friendly)}</li>`;
          const message = document.documentElement.classList.contains("show-advanced")
            ? `${friendly} ${t("errors.rawDetail")}: ${rawErrorText(err).slice(0, 280)}`
            : friendly;
          showToast(message, true);
        } finally {
          if (usbFormat.isConnected) usbFormat.textContent = label;
        }
      });
      return;
    }

    const usbEjectAll = e.target.closest(".btn-usb-eject-all");
    if (usbEjectAll) {
      runButtonTask(usbEjectAll, async () => {
        const letters = (usbEjectAll.dataset.letters || "").split(",").map((letter) => letter.trim()).filter(Boolean);
        const targets = usbTargets.get(usbEjectAll);
        if (!letters.length || new Set(letters).size !== letters.length || letters.some((letter) => !targets?.get(letter))) return;
        const label = usbEjectAll.textContent;
        usbEjectAll.textContent = t("toolkit.usb.cardReader.ejectingAll");
        const failures = [];
        let urgentWarning = "";
        const ejected = new Set();
        for (const letter of letters) {
          if (ejected.has(targets.get(letter).toLowerCase())) continue;
          if (!usbEjectAll.isConnected) {
            urgentWarning = t("toolkit.usb.cardReader.ejectAllPartial");
            break;
          }
          pendingUsbHints.delete($(`usb-locks-${letter}`));
          try {
            const expectedVolumeId = targets.get(letter);
            const result = await ejectUsbVolume(letter, expectedVolumeId);
            if (result.status === "ejected") {
              for (const id of result.ejected_volume_ids ?? []) ejected.add(id.toLowerCase());
            }
            if (result.status === "volume_ejected" || result.data_removed) {
              urgentWarning = t("toast.usbVolumeEjected", { letter });
              if (result.status !== "volume_ejected") urgentWarning += " " + usbEjectFailureMessage(result);
            }
            if (result.status !== "ejected") failures.push({
              letter,
              message: result.status === "volume_ejected" ? t("toast.usbVolumeEjected", { letter }) : usbEjectFailureMessage(result),
              result,
            });
            // Partial removal changes the membership of the enclosure.
            // Do not apply another old confirmation to the new topology.
            if (result.status === "volume_ejected" || result.data_removed) break;
          } catch (error) {
            failures.push({ letter, message: userErrorMessage(error) });
            console.error(`[ZeroTick:usb_eject_all:${letter}]`, error);
            if (showUsbUnconfirmed(error)) {
              showToast(userErrorMessage(error), true);
              return;
            }
            if (rawErrorText(error).includes("usb:busy")) {
              urgentWarning = userErrorMessage(error);
              break;
            }
          }
        }
        if (usbEjectAll.isConnected) usbEjectAll.textContent = label;
        if (urgentWarning) showToast(urgentWarning, true);
        const refreshed = await refreshUsbAfterAction(showToast);
        if (!refreshed) return;
        for (const failure of failures) {
          const current = refreshed.drives?.find((d) => d.letter.replace(":", "").toUpperCase() === failure.letter);
          if (!current?.volume_id || current.volume_id !== targets.get(failure.letter)) continue;
          const listEl = $(`usb-locks-${failure.letter}`);
          if (listEl) listEl.innerHTML = [
            `<li class="result-msg warn">${escapeHtml(failure.message)}</li>`,
            renderUsbBlockers(failure.result),
          ].join("");
        }
        if (!urgentWarning) showToast(
          t(failures.length ? "toolkit.usb.cardReader.ejectAllPartial" : "toolkit.usb.cardReader.ejectAllComplete"),
          failures.length > 0,
        );
      });
      return;
    }

    const usbEject = e.target.closest(".btn-usb-eject");
    if (usbEject) {
      const letter = usbEject.dataset.letter;
      const listEl = $(`usb-locks-${letter}`);
      pendingUsbHints.delete(listEl);
      const expectedVolumeId = usbTargets.get(usbEject)?.get(letter);
      if (!usbEject.isConnected || usbEject.disabled || !expectedVolumeId) return;
      const originalLabel = usbEject.textContent;
      usbEject.disabled = true;
      usbEject.textContent = t("toolkit.usb.ejecting");
      try {
        const result = await ejectUsbVolume(letter, expectedVolumeId);
        if (result.status === "ejected" || result.status === "volume_ejected") {
          showToast(
            t(result.status === "volume_ejected" ? "toast.usbVolumeEjected" : "toast.usbEjected", { letter }),
            result.status === "volume_ejected",
          );
          await refreshUsbAfterAction(showToast);
        } else {
          const message = result.data_removed
            ? t("toast.usbVolumeEjected", { letter }) + " " + usbEjectFailureMessage(result)
            : usbEjectFailureMessage(result);
          listEl.innerHTML = [
            `<li class="result-msg warn">${escapeHtml(message)}</li>`,
            renderUsbBlockers(result),
          ].join("");
          showToast(result.data_removed ? message : t("toolkit.usb.ejectBlockedShort"), true);
          if (result.data_removed) await refreshUsbAfterAction(showToast);
        }
      } catch (err) {
        showUsbUnconfirmed(err);
        notifyOperationError(showToast, err, "usb_eject");
      } finally {
        if (usbEject.isConnected) {
          usbEject.disabled = false;
          usbEject.textContent = originalLabel;
        }
      }
      return;
    }

    const btSettings = e.target.closest(".btn-bt-settings");
    if (btSettings) {
      await runButtonTask(btSettings, async () => {
        if (!btSettings.isConnected) return;
        bluetoothSettingsPending = true;
        try {
          await invoke("open_bluetooth_settings");
        } catch (error) {
          bluetoothSettingsPending = false;
          notifyOperationError(showToast, error, "open_bluetooth_settings");
        }
      });
      return;
    }

    const btReconnect = e.target.closest(".btn-bt-reconnect");
    if (btReconnect) {
      if (!btReconnect.isConnected || btReconnect.disabled) return;
      try {
        await invoke("bluetooth_reconnect_device", { instanceId: btReconnect.dataset.id });
        showToast(t("toast.btReconnect"), false);
      } catch (err) {
        notifyOperationError(showToast, err, "bluetooth_reconnect_device");
      }
      await refreshBluetooth();
      return;
    }

    const btRemove = e.target.closest(".btn-bt-remove");
    if (btRemove) {
      const deviceName = btRemove.dataset.name || t("toolkit.bluetooth.unknownDevice");
      if (!await openBluetoothRemoveDialog(deviceName) || !btRemove.isConnected || btRemove.disabled) return;
      try {
        await invoke("bluetooth_remove_device", { instanceId: btRemove.dataset.id });
        showToast(t("toast.btRemoved"), false);
      } catch (err) {
        notifyOperationError(showToast, err, "bluetooth_remove_device");
      }
      await refreshBluetooth();
      return;
    }

  });

  let networkBusy = false;
  const runNetworkAction = (button, task) => {
    if (networkBusy || !button || button.disabled) return;
    networkBusy = true;
    const controls = ["btn-network-scan", "btn-network-speed", "btn-network-test", "btn-network-flush", "btn-network-repair", "network-target"]
      .map($).filter((control) => control && control !== button)
      .map((control) => ({ control, disabled: control.disabled }));
    controls.forEach(({ control }) => { control.disabled = true; });
    return runButtonTask(button, task).finally(() => {
      controls.forEach(({ control, disabled }) => { control.disabled = disabled; });
      networkBusy = false;
    });
  };

  $("btn-network-scan")?.addEventListener("click", (event) => {
    runNetworkAction(event.currentTarget, async () => {
      try {
        showNetworkPending("toolkit.loading");
        renderNetworkReport(await invoke("diagnose_network"));
      } catch (err) {
        showNetworkActionError(err, "diagnose_network", showToast);
      }
    });
  });

  $("btn-network-speed")?.addEventListener("click", (event) => {
    runNetworkAction(event.currentTarget, async () => {
    const el = $("network-result");
    setPanel(el, "loading", `<p class="result-empty">${escapeHtml(t("toolkit.network.speedTesting"))}</p>`);
    try {
      const r = await invoke("network_speed_test");
      renderNetworkSpeedResult(r);
      showToast(
        document.documentElement.classList.contains("show-advanced")
          ? `${t("toast.speedResultSimple", { speed: r.speed_mbps.toFixed(2) })} · ${t("toolkit.network.speedDuration")}: ${formatDuration(r.duration_ms)}`
          : t("toast.speedResultSimple", { speed: r.speed_mbps.toFixed(2) }),
        false,
      );
    } catch (err) {
      const message = formatSpeedTestError(err);
      setPanel(el, "crit", renderOperationError(err, "network_speed_test", "toolkit.network.speedError.unknown", message));
      const toastMessage = document.documentElement.classList.contains("show-advanced")
        ? `${message} ${t("errors.rawDetail")}: ${rawErrorText(err).slice(0, 280)}`
        : message;
      console.error("[ZeroTick:network_speed_test]", err);
      showToast(toastMessage, true);
    }
    });
  });

  $("btn-network-test")?.addEventListener("click", (event) => {
    runNetworkAction(event.currentTarget, async () => {
      try {
        const target = networkTarget();
        showNetworkPending("toolkit.network.target.testing");
        const probe = await invoke("network_test_connection", { target });
        const el = clearNetworkConclusion();
        el.className = `result-panel result-${probe.http_status != null ? "ok" : "warn"}`;
        el.insertAdjacentHTML("afterbegin", `<section class="network-action-result" aria-live="polite">${renderConnectionProbe(probe, "toolkit.network.target.resultTitle")}<p class="result-muted">${escapeHtml(t("toolkit.network.target.scope"))}</p><p class="result-muted">${escapeHtml(t("toolkit.network.target.previousSnapshot"))}</p></section>`);
      } catch (err) {
        showNetworkActionError(err, "network_test_connection", showToast);
      }
    });
  });

  for (const [buttonId, command, flushOnly] of [
    ["btn-network-repair", "repair_network", false],
    ["btn-network-flush", "network_flush_dns", true],
  ]) {
    $(buttonId)?.addEventListener("click", (event) => {
      runNetworkAction(event.currentTarget, async () => {
        try {
          const action = await confirmNetworkRepair(flushOnly);
          if (!action) return;
          if (["winsock", "tcpip", "register_dns", "ip_release", "ip_renew"].includes(action)) {
            showNetworkPending("toolkit.network.target.running");
            const kind = action;
            const result = await invoke("network_reset_stack", { kind, confirmed: true });
            showToast(t(renderNetworkResetResult(result)), true);
            return;
          }
          const target = networkTarget();
          showNetworkPending("toolkit.network.target.running");
          const result = await invoke(action === "dns" ? "network_flush_dns" : "repair_network", { target });
          if (result.after) renderNetworkReport(result.after);
          const el = clearNetworkConclusion();
          el.className = `result-panel result-${networkRepairWarning(result) ? "warn" : "ok"}`;
          el.insertAdjacentHTML("afterbegin", renderNetworkRepairResult(result, action === "dns"));
          showToast(t(`toolkit.network.target.outcome.${networkRepairOutcome(result)}`), Boolean(networkRepairWarning(result)));
        } catch (err) {
          const stackActions = ["winsock", "tcpip", "register_dns", "ip_release", "ip_renew"];
          const errorContext = action === "dns"
            ? "network_flush_dns"
            : stackActions.includes(action)
              ? "network_reset_stack"
              : command;
          showNetworkActionError(err, errorContext, showToast);
        }
      });
    });
  }

  $("btn-audio-scan")?.addEventListener("click", () => refreshAudioDefaults(true));

  // The user makes the change in Windows. Launching the page alone is never
  // a successful switch. Read live roles once after returning from Settings.
  let soundSettingsPending = false;
  let bluetoothSettingsPending = false;
  const onSettingsReturn = () => {
    if (document.hidden || !document.hasFocus()) return;
    if (soundSettingsPending) {
      soundSettingsPending = false;
      void refreshAudioDefaults(false);
    }
    if (bluetoothSettingsPending) {
      bluetoothSettingsPending = false;
      void refreshBluetooth();
    }
  };
  window.addEventListener("focus", onSettingsReturn);
  document.addEventListener("visibilitychange", onSettingsReturn);
  $("btn-audio-settings")?.addEventListener("click", (event) => {
    runButtonTask(event.currentTarget, async () => {
      soundSettingsPending = true;
      try {
        await invoke("open_sound_settings");
        if (soundSettingsPending) showToast(t("toolkit.audio.settingsHint"), false);
      } catch (error) {
        soundSettingsPending = false;
        notifyOperationError(showToast, error, "open_sound_settings");
      }
    });
  });

  $("btn-audio-repair")?.addEventListener("click", (event) => {
    runButtonTask(event.currentTarget, async () => {
      try {
        if (!(await confirmAudioRepair())) return;
        const r = await invoke("repair_audio");
        if (r.after) renderAudioReport(r.after);
        const el = $("audio-result");
        el.querySelectorAll(":scope > .audio-repair-result, :scope > .diagnosis-guide, :scope > .result-head").forEach((node) => node.remove());
        const outcome = audioRepairOutcome(r);
        const warning = outcome === "needs_attention" || outcome === "unverified"
          || r.needs_admin || (r.service_errors?.length ?? 0) > 0;
        el.className = `result-panel result-${warning ? "warn" : "ok"}`;
        el.insertAdjacentHTML("afterbegin", renderAudioRepairResult(r));
        showToast(t(`toolkit.audio.repair.outcome.${outcome}`), warning);
      } catch (err) {
        const el = $("audio-result");
        el.querySelectorAll(":scope > .audio-repair-result, :scope > .diagnosis-guide, :scope > .result-head").forEach((node) => node.remove());
        el.className = "result-panel result-warn";
        el.insertAdjacentHTML("afterbegin", `<section class="audio-repair-result">${renderOperationError(err, "repair_audio", "toolkit.audio.repair.serviceFailed")}</section>`);
        notifyOperationError(showToast, err, "repair_audio");
      }
    });
  });

  $("btn-usb-scan")?.addEventListener("click", (event) => {
    runButtonTask(event.currentTarget, async () => {
      const requestId = ++usbRequestId;
      setPanel($("usb-result"), "loading", `<p class="result-empty">${escapeHtml(t("toolkit.loading"))}</p>`);
      try {
        const initial = await invoke("diagnose_usb_progressive", { requestId });
        if (requestId === usbRequestId) renderUsbReport(initial);
      } catch (err) {
        if (requestId === usbRequestId) setPanel($("usb-result"), "crit", renderOperationError(err, "diagnose_usb"));
      }
    });
  });

  $("btn-usb-repair")?.addEventListener("click", (event) => {
    runButtonTask(event.currentTarget, async () => {
      try {
        const r = await invoke("repair_usb");
        const report = await refreshUsbAfterAction(showToast);
        if (!report) return;
        const remainingIssue = Boolean(usbIssue(report));
        $("usb-result").insertAdjacentHTML("beforeend", renderRepairBlock(r, remainingIssue));
        showRepairOutcome(showToast, r, remainingIssue);
      } catch (err) {
        notifyOperationError(showToast, err, "repair_usb");
      }
    });
  });

  $("btn-bluetooth-scan")?.addEventListener("click", () => refreshBluetooth(null, true));

  $("btn-bluetooth-repair")?.addEventListener("click", (event) => {
    runButtonTask(event.currentTarget, async () => {
      try {
        const r = await invoke("repair_bluetooth");
        const report = await refreshBluetooth(r);
        showRepairOutcome(showToast, r, !report?.healthy);
      } catch (err) {
        notifyOperationError(showToast, err, "repair_bluetooth");
      }
    });
  });

  let deviceScanId = 0;
  async function refreshDevices() {
    const scanId = ++deviceScanId;
    setPanel($("devices-result"), "loading", `<p class="result-empty">${escapeHtml(t("toolkit.loading"))}</p>`);
    try {
      const report = await invoke("diagnose_devices");
      if (scanId !== deviceScanId) return false;
      renderDevicesReport(report);
      return true;
    } catch (err) {
      if (scanId !== deviceScanId) return false;
      setPanel($("devices-result"), "crit", renderOperationError(err, "diagnose_devices"));
      return true;
    }
  }
  $("btn-devices-scan")?.addEventListener("click", refreshDevices);

  $("btn-devices-rescan")?.addEventListener("click", (event) => {
    runButtonTask(event.currentTarget, async () => {
      try {
        const result = await invoke("rescan_devices");
        const currentScan = await refreshDevices();
        const message = result.success
          ? t("toolkit.devices.rescanDone")
          : result.needs_admin
            ? t("toolkit.devices.rescanAdmin")
            : t("toolkit.devices.rescanFailed");
        if (currentScan) $("devices-result").insertAdjacentHTML("beforeend", `<p class="repair-verdict ${result.success ? "ok" : "warn"}">${escapeHtml(message)}</p>${result.details ? `<p class="result-muted mono advanced-only">${escapeHtml(result.details)}</p>` : ""}`);
        showToast(message, !result.success);
      } catch (err) {
        notifyOperationError(showToast, err, "rescan_devices");
      }
    });
  });

  $("devices-result")?.addEventListener("click", async (event) => {
    const button = event.target.closest(".btn-device-driver-action");
    if (!button?.isConnected || button.disabled) return;
    const row = button.closest(".toolkit-device-row");
    if (!row?.dataset.deviceId) return;
    const problem = {
      name: row?.querySelector(".device-name")?.textContent || t("events.unknownDevice"),
      device_id: row?.dataset.deviceId,
    };
    const actionId = button.dataset.action;
    const stillSelected = () => button.isConnected && row.isConnected
      && row.dataset.deviceId === problem.device_id && button.dataset.action === actionId;
    if (!(await confirmDriverAction(problem, actionId)) || !stillSelected()) return;
    let infPath = null;
    if (actionId === "install_inf") {
      infPath = await open({
        multiple: false,
        directory: false,
        filters: [{ name: t("toolkit.devices.infFilter"), extensions: ["inf"] }],
      });
      if (!infPath || !stillSelected()) return;
    }
    await runButtonTask(button, async () => {
      if (!stillSelected()) return;
      const resultEl = row?.querySelector(".driver-repair-result");
      if (resultEl) resultEl.innerHTML = `<p class="result-muted">${escapeHtml(t("toolkit.devices.repairing"))}</p>`;
      try {
        const result = await invoke("repair_device_driver", {
          deviceId: problem.device_id,
          actionId,
          infPath,
        });
        if (resultEl) resultEl.innerHTML = renderDriverRepairResult(result);
        showToast(t(result.verified ? "toolkit.devices.result.verified" : "toolkit.devices.result.notVerified", { code: result.after_code ?? "-" }), !result.verified);
        if (result.verified) await refreshDevices();
      } catch (err) {
        if (resultEl) resultEl.innerHTML = renderOperationError(err, "repair_device_driver");
        notifyOperationError(showToast, err, "repair_device_driver");
      }
    });
  });

  $("port-sort")?.addEventListener("change", () => {
    portSortMode = $("port-sort").value;
    if (portReportCache) renderPortScan(portReportCache);
  });
}
