interface IconProps {
  name: string
  className?: string
}

/** 使用 public/icons.svg 里的 Tabler sprite 符号。 */
export function Icon({ name, className }: IconProps) {
  return (
    <svg className={className ?? 'ic'} aria-hidden="true" focusable="false">
      <use href={'/icons.svg#ic-tabler-' + name + '-outline'} />
    </svg>
  )
}
