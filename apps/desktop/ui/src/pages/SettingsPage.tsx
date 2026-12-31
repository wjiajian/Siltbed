import { useCallback, useEffect, useRef, useState } from "react";
import type { DesktopTransport, ThemePreference } from "../api/types";
import type { ToastOptions } from "../App";
import type {
  AccessPolicyView,
  AppError,
  ConnectionStatusView,
  DaemonStatusView,
  MaintenanceOverviewView,
  RemoteProfileView,
} from "../bindings";
import { Icon } from "../components/Icon";
import { RemoteProviderWizard } from "../components/settings/RemoteProviderWizard";
import { SettingsAccessSection } from "../components/settings/SettingsAccessSection";
import { SettingsAppearanceSection } from "../components/settings/SettingsAppearanceSection";
import { SettingsEmbeddingSection } from "../components/settings/SettingsEmbeddingSection";
import { SettingsMaintenanceSection } from "../components/settings/SettingsMaintenanceSection";
import { SettingsSourcesSection } from "../components/settings/SettingsSourcesSection";
import { SettingsStatusSection } from "../components/settings/SettingsStatusSection";
import type { BackupBannerOutcome, ScanBannerOutcome } from "../hooks/useMaintenance";
import { useSettingsData } from "../hooks/useSettingsData";
import type { FluentIconName } from "../icons/fluentIcons";
import { summarizeMaintenanceSection } from "../utils/maintenanceFormat";
import {
  createEditRemoteDraft,
  createEmptyRemoteDraft,
  getRemoteDraft,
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

  const handleSelectSection = (next: SettingsSectionId) => {
    if (settings.settingsBusy || next === activeSection) return;
    if (activeSection === "search" && wizard !== null) {
      setWizardEntry(null);
      onRemoteStep1ProfileChange(undefined);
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
              disabled={settings.settingsBusy}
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
