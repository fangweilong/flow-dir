import type { OpFailure } from './types'
import { baseName, isWebdavPath, joinPath, pathKey } from './paths'

/** Resolve only individually identified files; incomplete failure reports stay failures. */
export async function resolveWebdavConflicts(options: {
  sources: string[]
  targetDir: string
  failed: OpFailure[]
  failedIndices?: number[]
  isDir: (path: string) => Promise<boolean>
  ask: (path: string) => Promise<boolean>
  overwrite: (source: string, destination: string) => Promise<boolean>
  onTypeError: () => void
}): Promise<number> {
  let resolved = 0
  for (const failure of options.failed) {
    if (failure.code !== 'EXISTS') continue
    const matching = options.sources.map((source, index) => ({ source, index }))
      .filter(({ source }) => pathKey(source) === pathKey(failure.path))
    if (matching.length !== 1 || !options.failedIndices?.includes(matching[0].index)) continue
    const { source } = matching[0]
    if (!isWebdavPath(source) && !isWebdavPath(options.targetDir)) continue
    const destination = joinPath(options.targetDir, baseName(source))
    try {
      if (await options.isDir(source) || await options.isDir(destination)) continue
      if (!await options.ask(source)) continue
      if (await options.isDir(source) || await options.isDir(destination)) continue
    } catch {
      options.onTypeError()
      continue
    }
    if (await options.overwrite(source, destination)) resolved++
  }
  return resolved
}
