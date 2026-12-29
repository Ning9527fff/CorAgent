import type { Model } from "./api";

function modelValue(model: Model | null | undefined): string {
  const value = model?.model;
  return typeof value === "string" ? value.trim() : "";
}

/**
 * Concrete model ID the CLI resolves an alias to. Only a non-empty string is
 * trusted; older cached probes or providers that do not report it yield "".
 */
export function resolvedModelId(model: Model | null | undefined): string {
  const resolved = model?.resolvedModel;
  return typeof resolved === "string" ? resolved.trim() : "";
}

/** Trusted model name: probe displayName, then selection value, then resolved ID. */
export function modelDisplayName(model: Model | null | undefined): string {
  if (!model) return "";
  const name = typeof model.displayName === "string" ? model.displayName.trim() : "";
  if (name) return name;
  return modelValue(model) || resolvedModelId(model);
}

/**
 * Single-line label for the current model. The default alias keeps its
 * selection value, but leads with the concrete resolved model once the CLI
 * reports one so the user can see which model actually runs.
 */
export function modelLabel(model: Model | null | undefined): string {
  if (!model) return "";
  const name = modelDisplayName(model);
  const resolved = resolvedModelId(model);
  if (!resolved) return name;
  const value = modelValue(model);
  if (model.isDefault && resolved !== value) return resolved;
  return resolved === name || resolved === value ? name : `${name} · ${resolved}`;
}

/** Secondary identifier line: alias value plus the concrete model ID when known. */
export function modelOptionDetail(model: Model | null | undefined): string {
  if (!model) return "";
  const value = modelValue(model);
  const resolved = resolvedModelId(model);
  if (resolved && resolved !== value) {
    return value ? `${value} → ${resolved}` : resolved;
  }
  return value && value !== modelDisplayName(model) ? value : "";
}

/** Text for a model option in native select controls. */
export function modelOptionText(model: Model): string {
  const detail = modelOptionDetail(model);
  return `${modelDisplayName(model)}${detail ? ` (${detail})` : ""}${model.isDefault ? " · 推荐" : ""}`;
}
