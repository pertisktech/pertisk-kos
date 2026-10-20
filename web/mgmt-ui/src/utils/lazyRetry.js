import { lazy } from 'react'

const RELOAD_KEY = 'pertisk_chunk_reload'

/**
 * Lazy-load a route chunk. After a deploy the browser can still be running an
 * older bundle that asks for a hashed file the server no longer has. Reload
 * once so the fresh index.html pulls the current chunks.
 */
export function lazyWithRetry(importer) {
  return lazy(() =>
    importer()
      .then((mod) => {
        sessionStorage.removeItem(RELOAD_KEY)
        return mod
      })
      .catch((err) => {
        if (!sessionStorage.getItem(RELOAD_KEY)) {
          sessionStorage.setItem(RELOAD_KEY, '1')
          const url = new URL(window.location.href)
          url.searchParams.set('v', String(Date.now()))
          window.location.replace(url.toString())
          return new Promise(() => {})
        }
        sessionStorage.removeItem(RELOAD_KEY)
        throw err
      }),
  )
}
