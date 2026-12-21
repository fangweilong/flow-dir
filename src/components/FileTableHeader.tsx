import React from 'react'
import { HeaderCell, ColDivider } from './TableHeader'
import type { Translate } from '../i18n'
import type { SortKey, SortState } from '../types'
import type { FileColKey } from '../hooks/usePaneColumnResize'

export interface FileTableHeaderProps {
  t: Translate
  sort: SortState
  onSort: (key: SortKey) => void
  showSize: boolean
  showType: boolean
  showTime: boolean
  grid: string
  listMinWidth: string
  listSpan: string | undefined
  height: number
  /** Scrollbar width reclaimed so the columns line up with the rows. */
  gutter: number
  headerRef: React.RefObject<HTMLDivElement | null>
  startFileColDrag: (key: FileColKey, ev: React.PointerEvent<HTMLSpanElement>) => void
  resetCol: (key: 'size' | 'type' | 'time') => void
  onResetNameWidth: () => void
}

/** Sortable column headers for the details view; each column resizes from its right border. */
export function FileTableHeader({
  t,
  sort,
  onSort,
  showSize,
  showType,
  showTime,
  grid,
  listMinWidth,
  listSpan,
  height,
  gutter,
  headerRef,
  startFileColDrag,
  resetCol,
  onResetNameWidth,
}: FileTableHeaderProps) {
  return (
    <div className="relative shrink-0 overflow-hidden" style={{ height, marginRight: gutter }}>
      <div
        ref={headerRef}
        className="typo-list relative grid h-full items-center border-b border-line bg-surface-2 pr-1.5 text-muted"
        style={{ gridTemplateColumns: grid, minWidth: listMinWidth, width: listSpan }}
      >
        <div className="relative flex h-full min-w-0">
          <HeaderCell label={t('list.name')} k="name" sort={sort} onSort={onSort} align="left" />
          <ColDivider
            label={t('list.name')}
            title={t('list.nameWidthHint')}
            side="right"
            onPointerDown={(ev) => startFileColDrag('name', ev)}
            onDoubleClick={onResetNameWidth}
          />
        </div>
        {showSize && (
          <div className="relative flex h-full min-w-0">
            <HeaderCell label={t('list.size')} k="size" sort={sort} onSort={onSort} align="right" />
            <ColDivider
              label={t('list.size')}
              title={t('list.colWidthHint')}
              side="right"
              onPointerDown={(ev) => startFileColDrag('size', ev)}
              onDoubleClick={() => resetCol('size')}
            />
          </div>
        )}
        {showType && (
          <div className="relative flex h-full min-w-0">
            <HeaderCell label={t('list.type')} k="type" sort={sort} onSort={onSort} align="left" />
            <ColDivider
              label={t('list.type')}
              title={t('list.colWidthHint')}
              side="right"
              onPointerDown={(ev) => startFileColDrag('type', ev)}
              onDoubleClick={() => resetCol('type')}
            />
          </div>
        )}
        {showTime && (
          <div className="relative flex h-full min-w-0">
            <HeaderCell label={t('list.mtime')} k="mtime" sort={sort} onSort={onSort} align="left" />
            <ColDivider
              label={t('list.mtime')}
              title={t('list.colWidthHint')}
              side="right"
              onPointerDown={(ev) => startFileColDrag('time', ev)}
              onDoubleClick={() => resetCol('time')}
            />
          </div>
        )}
      </div>
    </div>
  )
}