import en from "./locales/en.js";
import { assembleLocaleBundle } from "./locales/assemble.js?lazy";
import { ALL_LANGUAGE_OPTIONS } from "./locales/catalog.js";

const bundles = new Map([["en", Promise.resolve(en)]]);
const definitions = new Map(ALL_LANGUAGE_OPTIONS.map((definition) => [definition.code, definition]));

export async function loadLocaleBundle(code) {
  const definition = definitions.get(code);
  if (!definition) throw new Error(`Unknown locale: ${code}`);
  if (!bundles.has(code)) {
    const load = Promise.resolve(assembleLocaleBundle(definition)).catch((error) => {
      bundles.delete(code);
      throw error;
    });
    bundles.set(code, load);
  }
  return bundles.get(code);
}

const LEGACY_KEY_ALIASES = {
  "toolkit.ok": "diag.bluetooth.ok",
  "toolkit.warn": "diag.bluetooth.warn",
  "toolkit.unknown": "diag.bluetooth.unknown",
  "toolkit.bluetooth.idle": "diag.bluetooth.idle",
  "toolkit.bluetooth.radioCount": "diag.bluetooth.radioCount",
  "toolkit.bluetooth.issues": "diag.bluetooth.issues",
  "toolkit.bluetooth.noIssues": "diag.bluetooth.noIssues",
};

export const LOCALE_OPTIONS = ALL_LANGUAGE_OPTIONS;
export const LANGUAGE_CATALOG = ALL_LANGUAGE_OPTIONS;

export function isLocaleInstalled(code) {
  return definitions.has(code);
}

let currentLocale = "en";
let dict = en;
let localeRequest = 0;

function getPath(obj, path) {
  return path.split(".").reduce((o, k) => (o && o[k] !== undefined ? o[k] : undefined), obj);
}

function interpolate(str, params) {
  if (!params) return str;
  return String(str).replace(/\{(\w+)\}/g, (_, k) =>
    params[k] !== undefined && params[k] !== null ? String(params[k]) : `{${k}}`,
  );
}

export function normalizeLocale(code) {
  return matchSupportedLocale(code);
}

export function matchSupportedLocale(code) {
  if (!code) return "en";
  const map = {
    zh: "zh-CN",
    "zh-Hans": "zh-CN",
    "zh-Hant": "zh-TW",
    pt: "pt-BR",
    no: "nb",
  };
  const mapped = map[code] ?? code;
  if (LANGUAGE_CATALOG.some((locale) => locale.code === mapped)) return mapped;
  const base = mapped.split("-")[0];
  if (LANGUAGE_CATALOG.some((locale) => locale.code === base)) return base;
  return "en";
}

export function getLocale() {
  return currentLocale;
}

export function t(key, params) {
  const alias = LEGACY_KEY_ALIASES[key];
  const val = getPath(dict, key)
    ?? (alias ? getPath(dict, alias) : undefined)
    ?? getPath(en, key)
    ?? key;
  if (typeof val !== "string" && typeof val !== "number") return String(key);
  return interpolate(String(val), params);
}

function applyToElement(el) {
  const key = el.getAttribute("data-i18n");
  if (!key) return;
  const attr = el.getAttribute("data-i18n-attr");
  const text = t(key);
  if (attr) {
    el.setAttribute(attr, text);
  } else {
    el.textContent = text;
  }
}

export function applyDom(root = document) {
  root.querySelectorAll("[data-i18n]").forEach(applyToElement);
  document.title = t("app.title");
}

export function fillLocaleSelect(select) {
  if (!select) return;
  const prev = select.value;
  select.replaceChildren();
  for (const locale of LOCALE_OPTIONS) {
    const option = document.createElement("option");
    option.value = locale.code;
    option.textContent = locale.label;
    select.append(option);
  }
  select.value = isLocaleInstalled(prev) ? prev : currentLocale;
}

export async function setLocale(code) {
  const request = ++localeRequest;
  const normalized = normalizeLocale(code);
  const bundle = await loadLocaleBundle(normalized);
  if (request !== localeRequest) return null;
  currentLocale = normalized;
  dict = bundle;
  const dir = dict.meta?.dir === "rtl" ? "rtl" : "ltr";
  document.documentElement.lang = currentLocale;
  document.documentElement.dir = dir;
  applyDom();
  return currentLocale;
}

export function getPageMeta(pageId) {
  return {
    title: t(`pages.${pageId}.title`),
    desc: t(`pages.${pageId}.desc`),
  };
}

export function formatTime(iso) {
  try {
    return new Date(iso).toLocaleTimeString(currentLocale, { hour12: false });
  } catch {
    return iso;
  }
}

/** Format an integer-millisecond measurement without losing available precision. */
export function formatDuration(durationMs) {
  const milliseconds = Math.max(0, Math.trunc(Number(durationMs) || 0));
  if (milliseconds < 1000) return `${milliseconds} ${t("units.ms")}`;
  const seconds = new Intl.NumberFormat(currentLocale, {
    useGrouping: false,
    maximumFractionDigits: 3,
  }).format(milliseconds / 1000);
  return `${seconds} ${t("units.sec")}`;
}
