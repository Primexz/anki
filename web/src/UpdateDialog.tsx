import { useEffect, useState } from 'react'
import { ExternalLink } from 'lucide-react'
import { endpoint } from './api'
import { readPreference, savePreference } from './preferences'
import { Dialog } from './ui'

const dismissedKey = 'anki-dismissed-release'
type Update = { installed: string; latest: string }

// Match the stable MAJOR.MINOR.PATCH format enforced by scripts/version.py.
function stable(version: unknown): version is string {
  return (
    typeof version === 'string' &&
    version.length <= 64 &&
    /^(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}$/.test(version)
  )
}

function newer(version: string, previous: string) {
  // Compare validated components without locale rules or Number precision limits.
  const before = previous.split('.')
  for (const [i, part] of version.split('.').entries()) {
    if (part !== before[i]) return BigInt(part) > BigInt(before[i])
  }
  return false
}

function dismissed(latest: string) {
  const saved = readPreference(dismissedKey)
  return stable(saved) && !newer(latest, saved)
}

async function checkForUpdate(signal: AbortSignal) {
  // A failed optional request, even a 401, must not expire the workspace session.
  const response = await fetch(endpoint + '/admin/updates', {
    cache: 'no-store',
    signal: AbortSignal.any([signal, AbortSignal.timeout(6000)]),
  })
  if (!response.ok) return
  const { installed_version: installed, latest_tag: tag } = await response.json()
  if (typeof tag !== 'string' || !tag.startsWith('v')) return
  const latest = tag.slice(1)
  if (!stable(installed) || !stable(latest) || !newer(latest, installed)) return
  return { installed, latest }
}

export function UpdateDialog({ blocked }: { blocked: boolean }) {
  const [update, setUpdate] = useState<Update>()
  useEffect(() => {
    const controller = new AbortController()
    const { signal } = controller
    let observer: MutationObserver | undefined
    function present(release: Update) {
      observer?.disconnect()
      if (signal.aborted || dismissed(release.latest)) return
      // Dialog cleanup removes `open` synchronously, but the queued close event can
      // arrive after React has detached the dialog. Recheck for a replacement too.
      const dialog = document.querySelector('dialog[open]')
      if (dialog) {
        observer = new MutationObserver(() => present(release))
        observer.observe(dialog, { attributeFilter: ['open'] })
        return
      }
      setUpdate(release)
    }
    void checkForUpdate(signal)
      .then((release) => {
        if (release) present(release)
      })
      .catch(() => {
        // Offline servers and older APIs should leave the workspace undisturbed.
      })
    return () => {
      controller.abort()
      observer?.disconnect()
    }
  }, [])
  useEffect(() => {
    if (!update) return
    const { latest } = update
    function syncDismissal(event: StorageEvent) {
      if (event.key === dismissedKey && dismissed(latest)) setUpdate(undefined)
    }
    window.addEventListener('storage', syncDismissal)
    return () => window.removeEventListener('storage', syncDismissal)
  }, [update])

  if (!update || blocked) return null
  const { installed, latest } = update
  function dismiss() {
    // Another tab may already have dismissed a newer release.
    if (!dismissed(latest)) savePreference(dismissedKey, latest)
    setUpdate(undefined)
  }
  return (
    <Dialog title="Anki update available" close={dismiss}>
      <div className="stack update-notice">
        <p id="update-versions">
          You’re running Anki <strong>v{installed}</strong>. The latest stable release is{' '}
          <strong>v{latest}</strong>.
        </p>
        <footer>
          <button data-focus aria-describedby="update-versions" onClick={dismiss}>
            Dismiss
          </button>
          <a
            className="button primary"
            href={'https://github.com/Primexz/anki/releases/tag/v' + latest}
            target="_blank"
            rel="noopener noreferrer"
            aria-description="Opens GitHub in a new tab"
          >
            View release notes <ExternalLink aria-hidden="true" />
          </a>
        </footer>
      </div>
    </Dialog>
  )
}
