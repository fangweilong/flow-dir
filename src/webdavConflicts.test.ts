import { describe, expect, it, vi } from 'vitest'
import { resolveWebdavConflicts } from './webdavConflicts'
import type { OpFailure } from './types'

const sources = ['C:\\data\\a.txt', 'C:\\data\\b.txt', 'C:\\data\\folder']
const failed = sources.map((path): OpFailure => ({ path, code: 'EXISTS', detail: '' }))
const targetDir = 'webdav://server/dest'

function setup() {
  return {
    sources, targetDir, failed, failedIndices: [0, 1, 2],
    isDir: vi.fn(async (path: string) => path === sources[2]),
    ask: vi.fn(async (path: string) => path === sources[0]),
    overwrite: vi.fn(async () => true),
    onTypeError: vi.fn(),
  }
}

describe('WebDAV file conflicts', () => {
  it('asks for each file, retries only the accepted file, and leaves directories failed', async () => {
    const options = setup()
    expect(await resolveWebdavConflicts(options)).toBe(1)
    expect(options.ask.mock.calls.map(([path]) => path)).toEqual(sources.slice(0, 2))
    expect(options.overwrite).toHaveBeenCalledTimes(1)
    expect(options.overwrite).toHaveBeenCalledWith(sources[0], 'webdav://server/dest/a.txt')
  })

  it('does not retry when source or destination type cannot be verified', async () => {
    const options = setup()
    options.isDir.mockRejectedValue(new Error('offline'))
    expect(await resolveWebdavConflicts(options)).toBe(0)
    expect(options.onTypeError).toHaveBeenCalledTimes(3)
    expect(options.ask).not.toHaveBeenCalled()
    expect(options.overwrite).not.toHaveBeenCalled()
  })

  it('rechecks types after confirmation and refuses a destination directory', async () => {
    const options = setup()
    options.failed = [failed[0]]
    options.isDir.mockImplementation(async (path) => path === 'webdav://server/dest/a.txt' && options.ask.mock.calls.length > 0)
    expect(await resolveWebdavConflicts(options)).toBe(0)
    expect(options.ask).toHaveBeenCalledOnce()
    expect(options.overwrite).not.toHaveBeenCalled()
  })

  it('rejects ambiguous and unindexed failures and does not replay successes', async () => {
    const options = setup()
    options.sources = [sources[0], sources[0], sources[1]]
    options.failed = [failed[0], failed[1]]
    options.failedIndices = [0]
    expect(await resolveWebdavConflicts(options)).toBe(0)
    expect(options.ask).not.toHaveBeenCalled()
  })
})
