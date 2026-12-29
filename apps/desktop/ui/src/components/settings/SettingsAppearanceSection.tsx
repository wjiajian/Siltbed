import type { ThemePreference } from "../../api/types";
import { Icon } from "../Icon";

interface SettingsAppearanceSectionProps {
  themePreference: ThemePreference;
  themeBusy: boolean;
  onChangeTheme(pref: ThemePreference): void;
}

const THEME_OPTIONS: readonly { id: ThemePreference; label: string }[] = [
  { id: "system", label: "跟随系统" },
  { id: "light", label: "浅色" },
  { id: "dark", label: "深色" },
];

export function SettingsAppearanceSection({
  themePreference,
  themeBusy,
  onChangeTheme,
}: SettingsAppearanceSectionProps) {
  return (
    <div className="settings-section-stack">
      <div className="settings-section-head">
        <h2 className="settings-title">外观</h2>
        <p className="muted">手动选的主题会一直保留。</p>
      </div>

      <div className="settings-card">
        <div className="settings-row">
          <Icon name="weather_moon" />
          <div className="settings-row-main">
            <p className="settings-row-title">主题</p>
            <p className="muted">默认跟随系统，手动选择后会保存并在下次打开时沿用</p>
          </div>
          <div className="theme-segmented" role="group" aria-label="选择主题">
            {THEME_OPTIONS.map((opt) => {
              const active = themePreference === opt.id;
              return (
                <button
                  key={opt.id}
                  type="button"
                  className={active ? "btn btn-selected" : "btn"}
                  aria-pressed={active}
                  disabled={themeBusy}
                  onClick={() => onChangeTheme(opt.id)}
                >
                  {opt.label}
                </button>
              );
            })}
          </div>
        </div>
      </div>
    </div>
  );
}
