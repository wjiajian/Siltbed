import type { RemoteProfileView } from "../bindings";

export type SettingsSectionId =
  | "access"
  | "sources"
  | "search"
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
