import type { ReflectApiEngineView, RemoteProfileView } from "../bindings";

export type SettingsSectionId =
  | "access"
  | "sources"
  | "search"
  | "reflect"
  | "appearance"
  | "status"
  | "maintenance";

/**
 * In-memory-only unsaved draft for the online embedding provider form (§18.3).
 *
 * Security invariant: `api_key` is NEVER included here and NEVER stored in React state.
 * The password input is strictly uncontrolled and cleared on every submit attempt.
 */
export interface RemoteProviderFormDraft {
  /** `null` when adding a new profile; existing profile name when editing. */
  profile: string | null;
  expectedSpecId: string | null;
  baseUrl: string;
  model: string;
  dimensions: string;
  minSimilarity: string;
}

/**
 * Separate storage for the new-provider draft vs per-profile edit drafts (§18.3), so a real
 * profile named `"__new__"` can never collide with the new-provider form.
 */
export interface RemoteProviderDraftStore {
  newDraft: RemoteProviderFormDraft | null;
  byProfile: Record<string, RemoteProviderFormDraft>;
}

export function createEmptyRemoteDraftStore(): RemoteProviderDraftStore {
  return { newDraft: null, byProfile: {} };
}

export function getRemoteDraft(
  store: RemoteProviderDraftStore,
  profile: string | null,
): RemoteProviderFormDraft | null {
  if (profile === null) {
    return store.newDraft;
  }
  return Object.prototype.hasOwnProperty.call(store.byProfile, profile)
    ? (store.byProfile[profile] ?? null)
    : null;
}

export function setRemoteDraft(
  store: RemoteProviderDraftStore,
  profile: string | null,
  draft: RemoteProviderFormDraft,
): RemoteProviderDraftStore {
  if (profile === null) {
    return { ...store, newDraft: draft };
  }
  return {
    ...store,
    byProfile: { ...store.byProfile, [profile]: draft },
  };
}

export function clearRemoteDraft(
  store: RemoteProviderDraftStore,
  profile: string | null,
): RemoteProviderDraftStore {
  if (profile === null) {
    return store.newDraft === null ? store : { ...store, newDraft: null };
  }
  if (!Object.prototype.hasOwnProperty.call(store.byProfile, profile)) {
    return store;
  }
  const nextByProfile = { ...store.byProfile };
  delete nextByProfile[profile];
  return { ...store, byProfile: nextByProfile };
}

export function createEmptyRemoteDraft(): RemoteProviderFormDraft {
  return {
    profile: null,
    expectedSpecId: null,
    baseUrl: "",
    model: "",
    dimensions: "",
    minSimilarity: "",
  };
}

export function createEditRemoteDraft(remote: RemoteProfileView): RemoteProviderFormDraft {
  return {
    profile: remote.profile,
    expectedSpecId: remote.spec_id,
    baseUrl: remote.base_url,
    model: remote.model,
    dimensions: String(remote.dimensions),
    minSimilarity: String(remote.min_similarity),
  };
}

export type RemoteWizardEntry = "add" | "edit" | "scope";

export type RemoteWizardState =
  | null
  | { step: 1; entry: RemoteWizardEntry; profile: string | null }
  | {
      step: 2;
      entry: RemoteWizardEntry;
      profile: string;
      selectedCanonicalIds: string[];
      includeEvents: boolean;
    }
  | {
      step: 3;
      entry: RemoteWizardEntry;
      profile: string;
      selectedCanonicalIds: string[];
      includeEvents: boolean;
    };

/**
 * In-memory-only unsaved draft for the Background Reflection custom API form (§11.3, §18.3).
 *
 * Security invariant: `api_key` is NEVER stored here or in React state. The password input is
 * strictly uncontrolled and cleared on every submit attempt.
 */
export interface ReflectApiFormDraft {
  /** `null` when adding a new API engine; existing engine name when editing. */
  name: string | null;
  expectedEngineId: string | null;
  baseUrl: string;
  model: string;
  jsonSchema: boolean;
}

export interface ReflectApiDraftStore {
  newDraft: ReflectApiFormDraft | null;
  byName: Record<string, ReflectApiFormDraft>;
}

export function createEmptyReflectApiDraftStore(): ReflectApiDraftStore {
  return { newDraft: null, byName: {} };
}

export function getReflectApiDraft(
  store: ReflectApiDraftStore,
  name: string | null,
): ReflectApiFormDraft | null {
  if (name === null) {
    return store.newDraft;
  }
  return Object.prototype.hasOwnProperty.call(store.byName, name)
    ? (store.byName[name] ?? null)
    : null;
}

export function setReflectApiDraft(
  store: ReflectApiDraftStore,
  name: string | null,
  draft: ReflectApiFormDraft,
): ReflectApiDraftStore {
  if (name === null) {
    return { ...store, newDraft: draft };
  }
  return {
    ...store,
    byName: { ...store.byName, [name]: draft },
  };
}

export function clearReflectApiDraft(
  store: ReflectApiDraftStore,
  name: string | null,
): ReflectApiDraftStore {
  if (name === null) {
    return store.newDraft === null ? store : { ...store, newDraft: null };
  }
  if (!Object.prototype.hasOwnProperty.call(store.byName, name)) {
    return store;
  }
  const nextByName = { ...store.byName };
  delete nextByName[name];
  return { ...store, byName: nextByName };
}

export function createEmptyReflectApiDraft(): ReflectApiFormDraft {
  return {
    name: null,
    expectedEngineId: null,
    baseUrl: "",
    model: "",
    jsonSchema: false,
  };
}

export function createEditReflectApiDraft(api: ReflectApiEngineView): ReflectApiFormDraft {
  return {
    name: api.name,
    expectedEngineId: api.engine_id,
    baseUrl: api.base_url,
    model: api.model,
    jsonSchema: api.json_schema,
  };
}

export type ReflectSubpageState =
  | null
  | { kind: "api"; name: string | null }
  | {
      kind: "consent";
      mode: "initial" | "edit_scope" | "reconsent";
      step: 1 | 2;
      selectedCanonicalIds: string[];
      includeBacklog: boolean;
    };
