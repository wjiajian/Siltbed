import { useCallback, useEffect, useRef, useState } from "react";
import type { DesktopTransport, ThemePreference } from "../api/types";
import type { ToastOptions } from "../App";
import type {
  AccessPolicyView,
  AppError,
  ConnectionStatusView,
  DaemonStatusView,
  MaintenanceOverviewView,
  ReflectApiEngineView,
  RemoteProfileView,
} from "../bindings";
import { Icon } from "../components/Icon";
import { ReflectApiSubpage } from "../components/settings/ReflectApiSubpage";
import { ReflectConsentSubpage } from "../components/settings/ReflectConsentSubpage";
import { RemoteProviderWizard } from "../components/settings/RemoteProviderWizard";
import { SettingsAccessSection } from "../components/settings/SettingsAccessSection";
import { SettingsAppearanceSection } from "../components/settings/SettingsAppearanceSection";
import { SettingsEmbeddingSection } from "../components/settings/SettingsEmbeddingSection";
import { SettingsMaintenanceSection } from "../components/settings/SettingsMaintenanceSection";
import { SettingsReflectSection } from "../components/settings/SettingsReflectSection";
import { SettingsSourcesSection } from "../components/settings/SettingsSourcesSection";
import { SettingsStatusSection } from "../components/settings/SettingsStatusSection";
import type { BackupBannerOutcome, ScanBannerOutcome } from "../hooks/useMaintenance";
import type { ReflectDataController } from "../hooks/useReflectData";
import { useSettingsData } from "../hooks/useSettingsData";
import type { FluentIconName } from "../icons/fluentIcons";
import { summarizeMaintenanceSection } from "../utils/maintenanceFormat";
import { summarizeReflectSection } from "../utils/reflectFormat";
import {
  createEditReflectApiDraft,
  createEditRemoteDraft,
  createEmptyReflectApiDraft,
  createEmptyRemoteDraft,
  getReflectApiDraft,
  getRemoteDraft,
  type ReflectSubpageState,
  type RemoteProviderDraftStore,
  type RemoteProviderFormDraft,
  type RemoteWizardState,
  type SettingsSectionId,
} from "../utils/settingsDraft";
import {
  summarizeAccessSection,
  summarizeEmbeddingSection,
  summarizeSourcesSection,
  summarizeStatusSection,
  themeLabel,
  type EmbeddingRetryAction,
} from "../utils/settingsFormat";

export interface SettingsPageProps {
  transport: DesktopTransport;
  activeSection: SettingsSectionId;
  onSelectSection(section: SettingsSectionId): void;
  themePreference: ThemePreference;
  themeBusy: boolean;
  connectionStatus: ConnectionStatusView;
  daemonStatus: DaemonStatusView | null;
  accessPolicy: AccessPolicyView | null;
  accessPolicyFailed: boolean;
  refreshing: boolean;
  presenceGated: boolean;
  presenceBusy: boolean;
  presenceGateError: string | null;
  maskActivationSeq: number;
  contentVersion?: number;
  pollTick: number;
  focusTick: number;
  reconnectToken: number;
  remoteDrafts: RemoteProviderDraftStore;
  onSetRemoteDraft(profile: string | null, draft: RemoteProviderFormDraft): void;
  onClearRemoteDraft(profile: string | null): void;
  remoteStep1Profile: string | null | undefined;
  onRemoteStep1ProfileChange(profile: string | null | undefined): void;
  onChangeTheme(pref: ThemePreference): void;
  onRefreshStatus(): void;
  onAccessPolicyUpdated(policy: AccessPolicyView): void;
  onMutationBusyChange(busy: boolean): void;
  onSettingsMutationComplete(): void;
  onVerifyPresence(): void;
  onConnectionIssue(err: AppError): void;
  onOutcomeUnknown(message: string): void;
  onToast(
    message: string,
    severity: "success" | "warning" | "error",
    opts?: ToastOptions,
  ): void;
  // D4 Maintenance state owned by App's useMaintenance hook (§20.5)
  maintenanceOverview?: MaintenanceOverviewView | null;
  maintenanceOverviewLoading?: boolean;
  maintenanceOverviewError?: AppError | null;
  backupBusy?: boolean;
  backupResult?: BackupBannerOutcome | null;
  scanBusy?: boolean;
  scanResult?: ScanBannerOutcome | null;
  cleanupRetryNote?: string | null;
  onReloadMaintenanceOverview?(): void;
  onCreateBackup?(): void;
  onTriggerScan?(): void;
  onRetryCleanup?(): void;
  // R2 Background Reflection state owned by App's useReflectData hook (§11.3)
  reflect?: ReflectDataController;
  initialReflectSubpage?: ReflectSubpageState;
  onGoToPendingFromReflect?(): void;
}

interface SectionNavItem {
  id: SettingsSectionId;
  icon: FluentIconName;
  title: string;
  summary: string;
}

export function SettingsPage({
  transport,
  activeSection,
  onSelectSection,
  themePreference,
  themeBusy,
  connectionStatus,
  daemonStatus,
  accessPolicy,
  accessPolicyFailed,
  refreshing,
  presenceGated,
  presenceBusy,
  presenceGateError,
  maskActivationSeq,
  contentVersion = 0,
  pollTick,
  focusTick,
  reconnectToken,
  remoteDrafts,
  onSetRemoteDraft,
  onClearRemoteDraft,
  remoteStep1Profile,
  onRemoteStep1ProfileChange,
  onChangeTheme,
  onRefreshStatus,
  onAccessPolicyUpdated,
  onMutationBusyChange,
  onSettingsMutationComplete,
  onVerifyPresence,
  onConnectionIssue,
  onOutcomeUnknown,
  onToast,
  maintenanceOverview = null,
  maintenanceOverviewLoading = false,
  maintenanceOverviewError = null,
  backupBusy = false,
  backupResult = null,
  scanBusy = false,
  scanResult = null,
  cleanupRetryNote = null,
  onReloadMaintenanceOverview,
  onCreateBackup,
  onTriggerScan,
  onRetryCleanup,
  reflect,
  initialReflectSubpage = null,
  onGoToPendingFromReflect,
}: SettingsPageProps) {
  const [wizardEntry, setWizardEntry] = useState<{
    state: Exclude<RemoteWizardState, null>;
    openedAtMaskSeq: number;
  } | null>(() => {
    if (activeSection !== "search" || remoteStep1Profile === undefined) {
      return null;
    }
    if (!getRemoteDraft(remoteDrafts, remoteStep1Profile)) {
      return null;
    }
    return {
      state: {
        step: 1,
        entry: remoteStep1Profile === null ? "add" : "edit",
        profile: remoteStep1Profile,
      },
      openedAtMaskSeq: maskActivationSeq,
    };
  });

  // Derived synchronously: whenever `maskActivationSeq` advances (masking activates), any open
  // wizard unmounts immediately on the same render, purging all project names, stats, and typed
  // host and returning to the section home (§18.3).
  const wizard: RemoteWizardState =
    activeSection === "search" &&
    wizardEntry !== null &&
    wizardEntry.openedAtMaskSeq === maskActivationSeq
      ? wizardEntry.state
      : null;

  const [reflectSubpageEntry, setReflectSubpageEntry] = useState<{
    state: Exclude<ReflectSubpageState, null>;
    openedAtMaskSeq: number;
  } | null>(() => {
    if (activeSection !== "reflect" || !initialReflectSubpage) {
      return null;
    }
    return {
      state: initialReflectSubpage,
      openedAtMaskSeq: maskActivationSeq,
    };
  });

  // Synchronously closes any open reflect subpage when masking activates (§11.3).
  const reflectSubpage: ReflectSubpageState =
    activeSection === "reflect" &&
    reflectSubpageEntry !== null &&
    reflectSubpageEntry.openedAtMaskSeq === maskActivationSeq
      ? reflectSubpageEntry.state
      : null;

  const updateReflectSubpage = useCallback(
    (next: ReflectSubpageState) => {
      setReflectSubpageEntry(next ? { state: next, openedAtMaskSeq: maskActivationSeq } : null);
    },
    [maskActivationSeq],
  );

  const settings = useSettingsData({
    transport,
    activeSection,
    accessPolicy,
    pollTick,
    focusTick,
    reconnectToken,
    onAccessPolicyUpdated,
    onMutationBusyChange,
    onSettingsMutationComplete,
    onConnectionIssue,
    onOutcomeUnknown,
    onToast,
  });

  const updateWizard = useCallback(
    (next: RemoteWizardState) => {
      setWizardEntry(next ? { state: next, openedAtMaskSeq: maskActivationSeq } : null);
      onRemoteStep1ProfileChange(next !== null && next.step === 1 ? next.profile : undefined);
    },
    [maskActivationSeq, onRemoteStep1ProfileChange],
  );

  const handleOpenAddRemote = () => {
    if (!getRemoteDraft(remoteDrafts, null)) {
      onSetRemoteDraft(null, createEmptyRemoteDraft());
    }
    updateWizard({ step: 1, entry: "add", profile: null });
  };

  const handleOpenEditRemote = (remote: RemoteProfileView) => {
    if (!getRemoteDraft(remoteDrafts, remote.profile)) {
      onSetRemoteDraft(remote.profile, createEditRemoteDraft(remote));
    }
    updateWizard({ step: 1, entry: "edit", profile: remote.profile });
  };

  const handleBackToEditStep1 = (remote: RemoteProfileView) => {
    if (!getRemoteDraft(remoteDrafts, remote.profile)) {
      onSetRemoteDraft(remote.profile, createEditRemoteDraft(remote));
    }
    updateWizard({ step: 1, entry: "edit", profile: remote.profile });
  };

  const handleOpenSelectScope = (remote: RemoteProfileView) => {
    updateWizard({
      step: 2,
      entry: "scope",
      profile: remote.profile,
      selectedCanonicalIds: [],
      includeEvents: false,
    });
  };

  const handleRetrySyncAction = (action: EmbeddingRetryAction) => {
    if (action.kind === "disable") {
      void settings.disableEmbedding();
      return;
    }
    if (action.kind === "use_builtin") {
      const target = settings.embeddingCatalog?.models.find((m) => m.name === action.model);
      if (target) {
        void settings.useBuiltinModel(target);
      }
      return;
    }
    const target = settings.embeddingCatalog?.remotes.find((r) => r.profile === action.profile);
    if (target) {
      void settings.useRemoteProvider(target);
    }
  };

  const prevMaintenanceSectionRef = useRef<SettingsSectionId>(activeSection);
  useEffect(() => {
    const prev = prevMaintenanceSectionRef.current;
    prevMaintenanceSectionRef.current = activeSection;
    if (activeSection === "maintenance" && prev !== "maintenance") {
      onReloadMaintenanceOverview?.();
    }
  }, [activeSection, onReloadMaintenanceOverview]);

  const navItems: SectionNavItem[] = [
    {
      id: "access",
      icon: "shield_lock",
      title: "Agent 访问",
      summary: summarizeAccessSection(accessPolicy, accessPolicyFailed),
    },
    {
      id: "sources",
      icon: "chat",
      title: "对话来源",
      summary: summarizeSourcesSection(
        settings.sources,
        settings.sourcesLoading,
        settings.sourcesError,
      ),
    },
    {
      id: "search",
      icon: "search",
      title: "语义搜索",
      summary: summarizeEmbeddingSection(
        settings.embeddingCatalog,
        settings.embeddingStatus,
        settings.embeddingCatalogLoading || settings.embeddingStatusLoading,
        settings.embeddingCatalogError,
        settings.embeddingStatusError,
        settings.runtimeSync,
      ),
    },
    {
      id: "reflect",
      icon: "sparkle",
      title: "后台整理",
      summary: reflect
        ? summarizeReflectSection({
            status: reflect.status,
            statusLoading: reflect.statusLoading,
            statusError: reflect.statusError,
            engines: reflect.engines,
            enginesError: reflect.enginesError,
          })
        : "没有读到",
    },
    {
      id: "appearance",
      icon: "weather_moon",
      title: "外观",
      summary: themeLabel(themePreference),
    },
    {
      id: "status",
      icon: "pulse",
      title: "运行状态",
      summary: summarizeStatusSection(daemonStatus),
    },
    {
      id: "maintenance",
      icon: "database",
      title: "备份与维护",
      summary: summarizeMaintenanceSection({
        daemonStatus,
        overview: maintenanceOverview,
        overviewLoading: maintenanceOverviewLoading,
        overviewError: maintenanceOverviewError,
      }),
    },
  ];

  const anySettingsBusy = settings.settingsBusy || Boolean(reflect?.mutating);

  const handleOpenAddReflectApi = () => {
    if (!reflect) return;
    if (!getReflectApiDraft(reflect.apiDrafts, null)) {
      reflect.setApiDraft(null, createEmptyReflectApiDraft());
    }
    updateReflectSubpage({ kind: "api", name: null });
  };

  const handleOpenEditReflectApi = (api: ReflectApiEngineView) => {
    if (!reflect) return;
    if (!getReflectApiDraft(reflect.apiDrafts, api.name)) {
      reflect.setApiDraft(api.name, createEditReflectApiDraft(api));
    }
    updateReflectSubpage({ kind: "api", name: api.name });
  };

  const handleOpenReflectConsent = (mode: "initial" | "edit_scope" | "reconsent") => {
    const existingConsent = reflect?.status?.consent ?? null;
    updateReflectSubpage({
      kind: "consent",
      mode,
      step: 1,
      selectedCanonicalIds:
        mode !== "initial" && existingConsent ? [...existingConsent.allowed_project_ids] : [],
      includeBacklog:
        mode !== "initial" && existingConsent ? existingConsent.include_backlog : false,
    });
  };

  const handleSelectSection = (next: SettingsSectionId) => {
    if (anySettingsBusy || next === activeSection) return;
    if (activeSection === "search" && wizard !== null) {
      setWizardEntry(null);
      onRemoteStep1ProfileChange(undefined);
    }
    if (activeSection === "reflect" && reflectSubpage !== null) {
      setReflectSubpageEntry(null);
    }
    onSelectSection(next);
  };

  const activeDraftProfile = wizard !== null ? wizard.profile : null;
  const activeDraft =
    getRemoteDraft(remoteDrafts, activeDraftProfile) ??
    (wizard !== null && wizard.profile !== null
      ? (() => {
          const found = settings.embeddingCatalog?.remotes.find(
            (r) => r.profile === wizard.profile,
          );
          return found ? createEditRemoteDraft(found) : createEmptyRemoteDraft();
        })()
      : createEmptyRemoteDraft());

  return (
    <div className="settings-layout">
      <nav className="settings-nav" aria-label="设置分区">
        {navItems.map((item) => {
          const current = activeSection === item.id;
          return (
            <button
              key={item.id}
              type="button"
              className="nav-item settings-nav-item"
              aria-current={current ? "true" : undefined}
              disabled={anySettingsBusy}
              onClick={() => handleSelectSection(item.id)}
            >
              <Icon name={item.icon} />
              <span className="settings-nav-text">
                <span className="settings-nav-title">{item.title}</span>
                <span className="settings-nav-sub">{item.summary}</span>
              </span>
            </button>
          );
        })}
      </nav>

      <section className="settings-detail" aria-label="设置详情">
        <div className="settings-detail-inner">
          {activeSection === "access" ? (
            <SettingsAccessSection
              accessPolicy={accessPolicy}
              busy={settings.settingsBusy}
              refreshing={refreshing}
              onUpdatePolicy={(patch) => void settings.updateAccessPolicy(patch)}
              onRetry={onRefreshStatus}
            />
          ) : activeSection === "sources" ? (
            <SettingsSourcesSection
              sources={settings.sources}
              loading={settings.sourcesLoading}
              error={settings.sourcesError}
              busy={settings.settingsBusy}
              onToggleEnabled={(src) => void settings.toggleSourceEnabled(src)}
              onPickDir={(src) => void settings.pickSourceDir(src)}
              onResetDir={(src) => void settings.resetSourceDir(src)}
              onRetry={() => void settings.reloadSources()}
            />
          ) : activeSection === "search" ? (
            wizard !== null && settings.embeddingCatalog ? (
              <RemoteProviderWizard
                transport={transport}
                wizard={wizard}
                catalog={settings.embeddingCatalog}
                consentRevision={
                  settings.effectiveConsentRevision ?? settings.embeddingCatalog.consent_revision
                }
                draft={activeDraft}
                busy={settings.settingsBusy}
                presenceGated={presenceGated}
                presenceBusy={presenceBusy}
                presenceGateError={presenceGateError}
                maskEpoch={maskActivationSeq}
                contentVersion={contentVersion}
                onDraftChange={(next) => onSetRemoteDraft(next.profile, next)}
                onClearDraft={() => onClearRemoteDraft(activeDraftProfile)}
                onBackToEditStep1={handleBackToEditStep1}
                onWizardChange={updateWizard}
                onSaveRemote={settings.saveRemoteProvider}
                onGrantConsent={settings.grantRemoteConsent}
                onVerifyPresence={onVerifyPresence}
                onConnectionIssue={onConnectionIssue}
              />
            ) : (
              <SettingsEmbeddingSection
                catalog={settings.embeddingCatalog}
                catalogLoading={settings.embeddingCatalogLoading}
                catalogError={settings.embeddingCatalogError}
                embeddingStatus={settings.embeddingStatus}
                embeddingStatusError={settings.embeddingStatusError}
                runtimeSync={settings.runtimeSync}
                effectiveConsent={settings.effectiveConsent}
                consentError={settings.consentError}
                consentUnknown={settings.consentUnknown}
                downloadStatus={settings.downloadStatus}
                busy={settings.settingsBusy}
                onDisableEmbedding={() => void settings.disableEmbedding()}
                onUseBuiltin={(m) => void settings.useBuiltinModel(m)}
                onStartDownload={(m) => void settings.startModelDownload(m)}
                onPauseDownload={() => void settings.pauseModelDownload()}
                onOpenAddRemote={handleOpenAddRemote}
                onOpenEditRemote={handleOpenEditRemote}
                onOpenSelectScope={handleOpenSelectScope}
                onUseRemote={(r) => void settings.useRemoteProvider(r)}
                onRevokeConsent={() => void settings.revokeRemoteConsent()}
                onRetrySyncAction={handleRetrySyncAction}
                onRetry={() => {
                  void settings.reloadEmbeddingCatalog();
                  void settings.reloadEmbeddingStatus();
                  void settings.reloadConsentSummary();
                }}
              />
            )
          ) : activeSection === "reflect" && reflect ? (
            reflectSubpage?.kind === "api" ? (
              (() => {
                const existingApi =
                  reflectSubpage.name !== null
                    ? (reflect.engines?.apis.find((a) => a.name === reflectSubpage.name) ?? null)
                    : null;
                const apiDraft =
                  getReflectApiDraft(reflect.apiDrafts, reflectSubpage.name) ??
                  (existingApi
                    ? createEditReflectApiDraft(existingApi)
                    : createEmptyReflectApiDraft());
                return (
                  <ReflectApiSubpage
                    draft={apiDraft}
                    existingApi={existingApi}
                    busy={anySettingsBusy}
                    onDraftChange={(next) => reflect.setApiDraft(reflectSubpage.name, next)}
                    onClearDraft={() => reflect.clearApiDraft(reflectSubpage.name)}
                    onSaveApi={reflect.saveApi}
                    onClose={() => updateReflectSubpage(null)}
                  />
                );
              })()
            ) : reflectSubpage?.kind === "consent" ? (
              <ReflectConsentSubpage
                transport={transport}
                state={reflectSubpage}
                engines={reflect.engines}
                busy={anySettingsBusy}
                presenceGated={presenceGated}
                presenceBusy={presenceBusy}
                presenceGateError={presenceGateError}
                maskEpoch={maskActivationSeq}
                contentVersion={contentVersion}
                onStateChange={(next) => updateReflectSubpage(next)}
                onGrantConsent={reflect.grantConsent}
                onClose={() => updateReflectSubpage(null)}
                onVerifyPresence={onVerifyPresence}
                onConnectionIssue={onConnectionIssue}
              />
            ) : (
              <SettingsReflectSection
                reflect={reflect}
                busy={anySettingsBusy}
                onOpenAddApi={handleOpenAddReflectApi}
                onOpenEditApi={handleOpenEditReflectApi}
                onOpenConsent={handleOpenReflectConsent}
                onGoToPendingReviews={() => onGoToPendingFromReflect?.()}
              />
            )
          ) : activeSection === "appearance" ? (
            <SettingsAppearanceSection
              themePreference={themePreference}
              themeBusy={themeBusy}
              onChangeTheme={onChangeTheme}
            />
          ) : activeSection === "maintenance" ? (
            <SettingsMaintenanceSection
              daemonStatus={daemonStatus}
              overview={maintenanceOverview}
              overviewLoading={maintenanceOverviewLoading}
              overviewError={maintenanceOverviewError}
              backupBusy={backupBusy}
              backupResult={backupResult}
              scanBusy={scanBusy}
              scanResult={scanResult}
              cleanupRetryNote={cleanupRetryNote}
              onReloadOverview={() => onReloadMaintenanceOverview?.()}
              onCreateBackup={() => onCreateBackup?.()}
              onTriggerScan={() => onTriggerScan?.()}
              onRetryCleanup={() => onRetryCleanup?.()}
              onOpenStatusSection={() => handleSelectSection("status")}
            />
          ) : (
            <SettingsStatusSection
              connectionStatus={connectionStatus}
              daemonStatus={daemonStatus}
              accessPolicy={accessPolicy}
              refreshing={refreshing}
              onRefreshStatus={onRefreshStatus}
              onOpenMaintenanceSection={() => handleSelectSection("maintenance")}
            />
          )}
        </div>
      </section>
    </div>
  );
}
