import { useCallback, useRef, useState } from 'react'
import type { MutableRefObject } from 'react'
import type { LandedItem, OpKind, OpProgress } from '../types'
import type { Settings } from '../persist'
import { errorKey } from '../i18n'
import type { Translate } from '../i18n'
import type { SyncAction } from '../ComparePanel'
import { notifyOp, opRetryElevated, opStart, pathIsDir } from '../api'
import { errorCode } from '../errorCode'
import { isWebdavPath, joinPath, parentPath, pathKey } from '../paths'
import { resolveWebdavConflicts } from '../webdavConflicts'
import { protectionError, protectWord } from '../protection'
import type { ProtectPromptState } from '../protection'
import { undoEntryFor } from '../undo'
import type { OpRequestShape, UndoPayload } from '../undo'
import { landedIndices } from '../undoLanded'
import { useArchiveJobs } from './useArchiveJobs'
import { useTaskbarProgress } from './useTaskbarProgress'
import { useUndoHistory, useUndoReplay } from './useUndoHistory'

// Re-exported for ModalContainer, which reports operation failures with the same mapping.
export { errorCode } from '../errorCode'

function uid(prefix: string): string {
  return `${prefix}-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 7)}`
}

// The shell reports the item it actually created; a "keep both" conflict lands as
// `name (1).ext`, so undo must target that path rather than the requested name.
function landedMap(items: LandedItem[] | undefined, list: readonly string[]) {
  const map = new Map<string, string>()
  for (const item of items ?? []) {
    const source = list[item.index]
    // `pathKey` keeps WebDAV paths case-sensitive; a plain lowercase would merge
    // `Report.txt` and `report.txt` into one undo entry.
    if (source) map.set(pathKey(source), item.path)
  }
  return map
}

export type ConflictPromptState = { path: string; onOverwrite: () => void; onSkip: () => void }

export type RunOpOptions = {
  targetDir?: string
  newName?: string
  newNames?: string[]
  permanent?: boolean
  overwrite?: boolean
  /** Paths the user already confirmed for the `protect_confirm` tier. */
  confirmedProtected?: string[]
  /** Actual destinations the shell reported (keyed by source), for redo bookkeeping. */
  onLanded?: (landed: ReadonlyMap<string, string>) => void
  after?: () => void
  record?: boolean
  dirsAfter?: string[]
  onDone?: (ok: boolean) => void
}

export interface UseFileOperationsProps {
  settingsRef: MutableRefObject<Settings>
  t: Translate
  showToast: (msg: string, timeout?: number) => void
  refreshPanes: () => void
  invalidateTree: (dir: string) => void
  invalidateGit: (dir: string) => void
}

export function useFileOperations({
  settingsRef,
  t,
  showToast,
  refreshPanes,
  invalidateTree,
  invalidateGit,
}: UseFileOperationsProps) {
  const [ops, setOps] = useState<Record<string, OpProgress>>({})
  const [elevating, setElevating] = useState<string | null>(null)
  // Prompts are queued: two protected operations can fail in the same tick (a pane move
  // and a drop from Explorer), and a single state slot would replace the first prompt's
  // confirm/cancel callback, leaving that operation's promise unresolved forever.
  const [protectPrompt, setCurrentProtectPrompt] = useState<ProtectPromptState | null>(null)
  const protectQueue = useRef<ProtectPromptState[]>([])
  const setProtectPrompt = useCallback((prompt: ProtectPromptState | null) => {
    const queue = protectQueue.current
    if (prompt) {
      queue.push(prompt)
      if (queue.length === 1) setCurrentProtectPrompt(prompt)
      return
    }
    queue.shift()
    setCurrentProtectPrompt(queue[0] ?? null)
  }, [])

  const [conflictPrompt, setConflictPrompt] = useState<ConflictPromptState | null>(null)
  const conflictQueue = useRef<ConflictPromptState[]>([])
  const askConflict = useCallback((path: string) => new Promise<boolean>((resolve) => {
    let answered = false
    const finish = (overwrite: boolean) => {
      if (answered) return
      answered = true
      conflictQueue.current.shift()
      setConflictPrompt(conflictQueue.current[0] ?? null)
      resolve(overwrite)
    }
    const prompt = { path, onOverwrite: () => finish(true), onSkip: () => finish(false) }
    conflictQueue.current.push(prompt)
    if (conflictQueue.current.length === 1) setConflictPrompt(prompt)
  }), [])

  const undo = useUndoHistory({ settingsRef })
  const { undoStack, redoStack, lastIrreversible, historyEpoch, pushUndo } = undo
  const opRequests = useRef<Record<string, OpRequestShape & { opId: string; record?: boolean }>>({})

  const archiveJobs = useArchiveJobs({ setOps, refreshPanes, showToast, t })
  useTaskbarProgress(ops)

  const runOp = useCallback(
    (kind: OpKind, sources: string[], options?: RunOpOptions) => {
      if (!sources.length) return
      const opId = uid('op')
      const request: OpRequestShape = {
        kind,
        sources,
        targetDir: options?.targetDir,
        newName: options?.newName,
        newNames: options?.newNames,
        permanent: options?.permanent,
        overwrite: options?.overwrite,
        confirmedProtected: options?.confirmedProtected,
      }
      opRequests.current[opId] = { opId, ...request, record: options?.record }
      const recordEntry = (
        payload: UndoPayload | null,
        dirs: string[],
        recorded: OpRequestShape = request,
      ) => {
        if (options?.record === false) return
        if (!payload) {
          if (kind === 'delete' && options?.permanent) lastIrreversible.current = true
          return
        }
        lastIrreversible.current = false
        pushUndo(payload, recorded, dirs)
      }
      // Redo replays `request.sources`, so a partial or cancelled batch must record only
      // the items that landed. Otherwise Ctrl+Y re-runs items the user never completed,
      // and the extra effects are missing from the entry pushed back onto the stack.
      const narrow = (keep: number[]): OpRequestShape => ({
        ...request,
        sources: keep.map((index) => sources[index]),
        newNames: request.newNames ? keep.map((index) => request.newNames![index]) : undefined,
      })
      setOps((prev) => ({
        ...prev,
        [opId]: {
          opId,
          phase: kind,
          current: 0,
          total: sources.length,
          name: null,
          work: 0,
          workTotal: 0,
          failedCount: 0,
          failed: [],
          done: false,
          aborted: false,
          error: null,
        },
      }))
      const drop = (delay: number) =>
        window.setTimeout(() => {
          delete opRequests.current[opId]
          setOps((prev) => {
            const next = { ...prev }
            delete next[opId]
            return next
          })
        }, delay)

      const remind = (text: string) => {
        if (!settingsRef.current.notifyOps || document.hasFocus()) return
        void notifyOp(t('notify.title'), text).catch(() => undefined)
      }
      const announce = (text: string) => {
        showToast(text)
        remind(text)
      }
      const launch = (confirmedProtected?: string[]) => {
        const pending = opRequests.current[opId]
        // A rule change between the prompt and the retry can surface a second path; keep
        // the earlier confirmations instead of asking the same question twice.
        const merged = confirmedProtected
          ? [...new Set([...(pending?.confirmedProtected ?? []), ...confirmedProtected])]
          : undefined
        if (pending && merged) pending.confirmedProtected = merged
        opStart(
          {
            opId,
            kind,
            sources,
            targetDir: options?.targetDir,
            newName: options?.newName,
            newNames: options?.newNames,
            permanent: options?.permanent,
            overwrite: options?.overwrite,
            confirmedProtected: merged,
          },
          (progress) => {
            setOps((prev) => (prev[opId] ? { ...prev, [opId]: progress } : prev))
            if (!progress.done) return
            const denied =
              progress.error?.code === 'ACCESS_DENIED' ||
              progress.failed.some((failure) => failure.code === 'ACCESS_DENIED')
            if (progress.error) {
              announce(t('op.failed', { code: t(errorKey(progress.error.code)) }))
              options?.onDone?.(false)
              if (!denied) drop(5000)
              return
            }
            if (progress.aborted) {
              // Items that finished before the cancel are already on disk; without a record
              // Ctrl+Z cannot reverse them. `succeeded` is authoritative (the failure list
              // is capped), and `undoEntryFor` keeps positional rename names aligned.
              const done = [...new Set(progress.succeeded ?? [])].sort((a, b) => a - b)
              const landings = landedMap(progress.landed, sources)
              options?.onLanded?.(landings)
              if (done.length) {
                const landed = new Set(done)
                recordEntry(
                  undoEntryFor(kind, sources, {
                    ...options,
                    skip: sources.filter((_, index) => !landed.has(index)),
                    landed: landings,
                  }),
                  options?.dirsAfter ?? [],
                  narrow(done),
                )
              }
              options?.after?.()
              refreshPanes()
              announce(t('op.canceled'))
              options?.onDone?.(false)
              drop(2500)
              return
            }
            if (progress.failedCount > 0) {
              const failed = progress.failedCount
              const ok = Math.max(0, progress.total - failed)
              announce(t('op.partial', { ok, failed }))
              const keep = landedIndices(sources, progress)
              const landed = new Set(keep)
              const landings = landedMap(progress.landed, sources)
              options?.onLanded?.(landings)
              recordEntry(
                undoEntryFor(kind, sources, {
                  ...options,
                  skip: sources.filter((_, index) => !landed.has(index)),
                  landed: landings,
                }),
                options?.dirsAfter ?? [],
                narrow(keep),
              )
              options?.after?.()
              refreshPanes()
              const eligible = (kind === 'copy' || kind === 'move') && !options?.overwrite &&
                !!options?.targetDir && (isWebdavPath(options.targetDir) || sources.some(isWebdavPath))
              const resolveConflicts = async () => {
                const resolved = eligible ? await resolveWebdavConflicts({
                  sources,
                  targetDir: options!.targetDir!,
                  failed: progress.failed,
                  failedIndices: progress.failedIndices,
                  isDir: (path) => pathIsDir(path, true),
                  ask: askConflict,
                  onTypeError: () => showToast(t('op.conflictTypeError')),
                  overwrite: async (source, destination) => {
                    const normalize = (path: string) => pathKey(path).replace(/\\/g, '/').replace(/\/+$/, '')
                    const affected = [source, destination].map(normalize)
                    const overlaps = (path: string) => {
                      const key = normalize(path)
                      return affected.some((item) => key === item || key.startsWith(item + '/') || item.startsWith(key + '/'))
                    }
                    const stale = (entry: (typeof undoStack.current)[number]) => {
                      const paths = entry.kind === 'copy' ? entry.created : entry.kind === 'delete' ? entry.paths :
                        entry.kind === 'move' ? entry.items.flatMap((item) => [item.from, item.to]) :
                          entry.items.flatMap((item) => [item.path, joinPath(parentPath(item.path), item.newName)])
                      return [...paths, ...entry.request.sources].some(overlaps)
                    }
                    undoStack.current = undoStack.current.filter((entry) => !stale(entry))
                    redoStack.current = redoStack.current.filter((entry) => !stale(entry))
                    undo.historyGen.current++
                    undo.lastIrreversible.current = true
                    undo.setHistoryEpoch((epoch) => epoch + 1)
                    const succeeded = await new Promise<boolean>((resolve) => {
                      runOp(kind, [source], {
                        ...options,
                        overwrite: true,
                        record: false,
                        onLanded: (retryLandings) => {
                          for (const [key, value] of retryLandings) landings.set(key, value)
                          options?.onLanded?.(landings)
                        },
                        onDone: resolve,
                      })
                    })
                    return succeeded
                  },
                }) : 0
                options?.onDone?.(resolved === failed)
              }
              void resolveConflicts()
              drop(denied ? 600_000 : 15000)
              return
            }
            const landed = landedMap(progress.landed, sources)
            options?.onLanded?.(landed)
            recordEntry(
              undoEntryFor(kind, sources, {
                ...options,
                landed,
              }),
              options?.dirsAfter ?? [],
            )
            options?.after?.()
            refreshPanes()
            remind(t('op.done'))
            options?.onDone?.(true)
            drop(800)
          },
        ).catch((e: unknown) => {
          const guard = protectionError(e)
          if (guard) {
            const blocked = guard.code === 'PROTECTED'
            setProtectPrompt({
              mode: blocked ? 'block' : 'confirm',
              paths: guard.paths,
              word: blocked ? '' : protectWord(kind),
              onConfirm: () => {
                setProtectPrompt(null)
                if (!blocked) launch(guard.paths)
              },
              onCancel: () => {
                setProtectPrompt(null)
                options?.onDone?.(false)
                if (!blocked) drop(0)
              },
            })
            if (blocked) {
              options?.onDone?.(false)
              drop(0)
            }
            return
          }
          showToast(t('op.failed', { code: t(errorKey(errorCode(e))) }))
          options?.onDone?.(false)
          drop(4000)
        })
      }
      launch(options?.confirmedProtected)
    },
    [askConflict, pushUndo, refreshPanes, settingsRef, showToast, t],
  )

  const retryElevated = useCallback(
    (opId: string) => {
      const request = opRequests.current[opId]
      if (!request || elevating) return
      // Replay only the items that were denied. A rename keeps its full batch because its
      // per-item names are positional.
      const failedPaths = new Set(
        (ops[opId]?.failed ?? []).map((failure) => failure.path.toLowerCase()),
      )
      const failedIndices = ops[opId]?.failedIndices ?? []
      const canSubset = request.kind !== 'rename' && !request.newName && !request.newNames
      // The failure list is capped at 200; the index list is not, so a large denied batch
      // retries completely instead of silently dropping the tail.
      const subsetSources = !canSubset
        ? request.sources
        : failedIndices.length
          ? failedIndices
              .map((index) => request.sources[index])
              .filter((source): source is string => Boolean(source))
          : request.sources.filter((source) => failedPaths.has(source.toLowerCase()))
      // Only the shell-level error carries no per-item paths; then the whole request is
      // the right unit to retry.
      const retry = subsetSources.length ? { ...request, sources: subsetSources } : request
      setElevating(opId)
      showToast(t('op.elevating'))
      opRetryElevated(retry)
        .then((report) => {
          refreshPanes()
          const keep = landedIndices(retry.sources, {
            succeeded: report.succeeded ?? [],
            failedIndices: report.failedIndices ?? [],
            failed: report.failed,
            failedCount: report.failedTotal,
            aborted: report.aborted,
          })
          const landings = landedMap(report.landed, retry.sources)
          // A capped landing report cannot say which path a tail item got. Recording the
          // requested name would make undo delete a pre-existing file on a "keep both"
          // conflict, so those items are left out of the history entry.
          const recordable = report.landedTruncated
            ? keep.filter((index) => landings.has(pathKey(retry.sources[index])))
            : keep
          const completed = recordable.map((index) => retry.sources[index])
          // The elevated run does not go through `runOp`, so its history entry has to be
          // recorded here or Ctrl+Z would skip over it.
          // An inverse operation replayed by undo/redo must not add a new history entry.
          if (!report.error && completed.length && request.record !== false) {
            const dirs = Array.from(
              new Set([
                ...(retry.targetDir ? [retry.targetDir] : []),
                ...completed.map((source) => parentPath(source)),
              ]),
            )
            const recorded = new Set(recordable)
            const entry = undoEntryFor(retry.kind, retry.sources, {
              targetDir: retry.targetDir,
              newName: retry.newName,
              newNames: retry.newNames,
              permanent: retry.permanent,
              skip: retry.sources.filter((_, index) => !recorded.has(index)),
              landed: landings,
            })
            if (entry) {
              pushUndo(
                entry,
                {
                  ...retry,
                  sources: completed,
                  newNames: retry.newNames
                    ? recordable.map((index) => retry.newNames![index])
                    : undefined,
                },
                dirs,
              )
            } else if (retry.kind === 'delete' && retry.permanent) {
              lastIrreversible.current = true
            }
          }
          if (report.error) {
            showToast(t('op.failed', { code: t(errorKey(report.error.code)) }))
          } else if (report.aborted) {
            // Items completed before the cancel are already on disk and already in the
            // undo stack; replaying them would duplicate copies or fail every move.
            // Renames are left whole because their names are positional and the backend
            // re-arms the complete request.
            const landed = new Set(keep)
            const remaining = retry.sources
              .map((_, index) => index)
              .filter((index) => !landed.has(index))
            if (
              remaining.length &&
              remaining.length < retry.sources.length &&
              retry.kind !== 'rename' &&
              !retry.newName &&
              !retry.newNames
            ) {
              opRequests.current[opId] = {
                ...retry,
                sources: remaining.map((index) => retry.sources[index]),
              }
              setOps((prev) => {
                const current = prev[opId]
                if (!current) return prev
                return {
                  ...prev,
                  [opId]: {
                    ...current,
                    // Every remaining source still has to run, so their indices restart at 0.
                    failedIndices: remaining.map((_, index) => index),
                  },
                }
              })
            }
            showToast(t('op.canceled'))
          } else if (report.failedTotal > 0) {
            showToast(
              t('op.partial', {
                ok: Math.max(0, retry.sources.length - report.failedTotal),
                failed: report.failedTotal,
              }),
            )
            // A second "retry elevated" click must only replay what still failed, or the
            // items that already landed would run a second time.
            const landed = new Set(keep)
            const failedIdxNew = retry.sources
              .map((_, index) => index)
              .filter((index) => !landed.has(index))
            opRequests.current[opId] = {
              ...retry,
              sources: failedIdxNew.map((index) => retry.sources[index]),
              newNames: retry.newNames
                ? failedIdxNew.map((index) => retry.newNames![index])
                : undefined,
            }
            setOps((prev) => {
              const current = prev[opId]
              if (!current) return prev
              return {
                ...prev,
                [opId]: {
                  ...current,
                  failed: report.failed,
                  failedCount: report.failedTotal,
                  // `opRequests` now holds only the failed sources, so their positions
                  // restart at 0: keeping the old indices would skip items on the next retry.
                  failedIndices: failedIdxNew.map((_, index) => index),
                },
              }
            })
          } else {
            showToast(t('op.done'))
            delete opRequests.current[opId]
            setOps((prev) => {
              if (!(opId in prev)) return prev
              const next = { ...prev }
              delete next[opId]
              return next
            })
          }
        })
        .catch((err: unknown) => {
          const code = errorCode(err)
          showToast(code === 'ELEVATION_CANCELED' ? t('op.canceled') : t('op.failed', { code: t(errorKey(code)) }))
        })
        .finally(() => setElevating(null))
    },
    [elevating, ops, pushUndo, refreshPanes, showToast, t],
  )

  const runStep = useCallback(
    (kind: OpKind, sources: string[], options: RunOpOptions = {}) => {
      const { promise, resolve } = Promise.withResolvers<boolean>()
      runOp(kind, sources, { ...options, record: false, onDone: resolve })
      return promise
    },
    [runOp],
  )

  const { undoLast, redoLast, undoTo } = useUndoReplay({
    undoStack,
    redoStack,
    historyGen: undo.historyGen,
    lastIrreversible,
    undoLimit: undo.undoLimit,
    setHistoryEpoch: undo.setHistoryEpoch,
    t,
    showToast,
    refreshPanes,
    invalidateTree,
    invalidateGit,
    runStep,
  })

  const runSyncActions = useCallback(
    (actions: SyncAction[]) => {
      const { promise, resolve } = Promise.withResolvers<boolean>()
      const copies = new Map<string, string[]>()
      const deletes: string[] = []
      for (const action of actions) {
        if (action.kind === 'copy') {
          const list = copies.get(action.targetDir) ?? []
          list.push(action.source)
          copies.set(action.targetDir, list)
        } else {
          deletes.push(...action.paths)
        }
      }
      const steps: (() => void)[] = []
      for (const [targetDir, sources] of copies) {
        steps.push(() =>
          runOp('copy', sources, {
            targetDir,
            overwrite: true,
            // A failed copy must stop the plan before the delete step: removing the
            // "extra" files after an incomplete copy leaves the destination worse than
            // either half of the sync alone. Report the failure so the panel keeps its
            // plan visible instead of announcing a completed sync.
            onDone: (ok) => (ok ? runNext() : resolve(false)),
          }),
        )
      }
      if (deletes.length) {
        steps.push(() =>
          runOp('delete', deletes, { onDone: (ok) => (ok ? runNext() : resolve(false)) }),
        )
      }
      let index = 0
      function runNext() {
        if (index >= steps.length) {
          resolve(true)
          return
        }
        steps[index++]()
      }
      runNext()
      return promise
    },
    [runOp],
  )

  return {
    ops,
    setOps,
    elevating,
    runOp,
    retryElevated,
    runSyncActions,
    undoLast,
    redoLast,
    undoTo,
    undoStack,
    redoStack,
    historyEpoch,
    protectPrompt,
    conflictPrompt,
    setProtectPrompt,
    ...archiveJobs,
  }
}
