import { FLUENT_ICON_PATHS, type FluentIconName } from "../icons/fluentIcons";

interface IconProps {
  name: FluentIconName;
  size?: 16 | 20 | 28 | 44;
  className?: string;
}

export function Icon({ name, size = 20, className }: IconProps) {
  const paths = FLUENT_ICON_PATHS[name];
  const cls = className ? `icon-svg ${className}` : "icon-svg";
  return (
    <svg
      aria-hidden="true"
      width={size}
      height={size}
      viewBox="0 0 20 20"
      fill="currentColor"
      className={cls}
    >
      {paths.map((d, idx) => (
        <path key={idx} d={d} />
      ))}
    </svg>
  );
}
