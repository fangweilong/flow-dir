import React from 'react'
import type { SortKey, SortState } from '../types'

export function HeaderCell({
  label,
  k,
  sort,
  onSort,
  align,
}: {
  label: string
  k: SortKey
  sort: SortState
  onSort: (k: SortKey) => void
  align: 'left' | 'right'
}) {
  const active = sort.key === k
  return (
    <button
      type="button"
      onClick={() => onSort(k)}
      className={`flex h-full w-full min-w-0 items-center gap-1 px-1.5 text-[0.84em] font-medium tracking-wide text-muted hover:text-fg ${
        align === 'right' ? 'justify-end' : 'justify-start'
      }`}
    >
      <span className="truncate">{label}</span>
      <span className={`shrink-0 text-[0.64em] ${active ? 'text-accent' : 'text-transparent'}`}>
        {sort.dir === 'asc' ? '▲' : '▼'}
      </span>
    </button>
  )
}

/** Hit area on a column border: drag resizes the column on that side, double-click resets it. */
export function ColDivider({
  label,
  title,
  side = 'left',
  onPointerDown,
  onDoubleClick,
}: {
  label: string
  title?: string
  side?: 'left' | 'right'
  onPointerDown: (ev: React.PointerEvent<HTMLSpanElement>) => void
  onDoubleClick: () => void
}) {
  return (
    <span
      role="separator"
      aria-orientation="vertical"
      aria-label={label}
      title={title}
      onPointerDown={onPointerDown}
      onDoubleClick={onDoubleClick}
      className={`absolute inset-y-0 z-10 w-2 cursor-col-resize touch-none select-none hover:bg-accent-soft/60 active:bg-accent ${
        side === 'right' ? 'right-0 translate-x-1/2' : 'left-0 -translate-x-1/2'
      }`}
    />
  )
}
