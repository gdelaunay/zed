// CI (release-binaries.yml) : attache le binaire release de Zed à la release
// du tag, sur la forge courante — Forgejo (API Gitea) ou GitHub (API REST +
// uploads). Les deux forges fournissent le même contexte
// (GITHUB_SERVER_URL, GITHUB_REPOSITORY, GITHUB_REF_NAME, GITHUB_TOKEN) ;
// c'est server_url qui départage.
//
//   node script/ci-release-asset.mjs --file dist/zed-<tag>-<cible>[.exe]
//
// --name : nom d'asset explicite (défaut : le nom du fichier).
//
// Idempotent : release créée si absente (course entre jobs matrice gérée),
// asset du même nom remplacé (re-run du tag). Outil de dev : français only.

import { openAsBlob, statSync } from 'node:fs'
import { basename, resolve } from 'node:path'

const server = process.env.GITHUB_SERVER_URL || 'https://github.com'
const repo = process.env.GITHUB_REPOSITORY
const tag = process.env.GITHUB_REF_NAME
const token = process.env.GITHUB_TOKEN
const arg = (name) => { const i = process.argv.indexOf(name); return i > -1 ? process.argv[i + 1] : null }
const file = arg('--file')
const nameOverride = arg('--name')
if (!repo || !tag || !token || !file) {
  console.error('Contexte CI manquant (GITHUB_REPOSITORY, GITHUB_REF_NAME, GITHUB_TOKEN, --file).')
  process.exit(1)
}

const github = server.includes('github.com')
const base = github ? 'https://api.github.com' : `${server}/api/v1`
const headers = {
  authorization: github ? `Bearer ${token}` : `token ${token}`,
  accept: 'application/json',
}
const asset = nameOverride || basename(file)
const binary = resolve(file)

async function api(path, options = {}) {
  const res = await fetch(`${base}${path}`, { ...options, headers: { ...headers, ...options.headers } })
  return res
}

// Release du tag : créée si absente. Deux jobs matrice peuvent la créer en
// même temps → un conflit de création se résout en relisant.
let release
const found = await api(`/repos/${repo}/releases/tags/${encodeURIComponent(tag)}`)
if (found.ok) {
  release = await found.json()
} else {
  const created = await api(`/repos/${repo}/releases`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    // Tag à suffixe (v1.0.0-dev.3) : pré-version, exclue de `releases/latest`
    // — sans quoi l'updater des installations stables la verrait.
    body: JSON.stringify({ tag_name: tag, name: tag, prerelease: tag.includes('-') }),
  })
  if (created.ok) release = await created.json()
  else {
    const retry = await api(`/repos/${repo}/releases/tags/${encodeURIComponent(tag)}`)
    if (!retry.ok) throw new Error(`Release impossible : ${created.status} ${await created.text()}`)
    release = await retry.json()
  }
}
console.log(`Release ${tag} : id ${release.id} (${github ? 'GitHub' : 'Forgejo'}).`)

// Asset du même nom (re-run) : supprimé avant ré-upload.
const assets = await (await api(`/repos/${repo}/releases/${release.id}/assets?per_page=100`)).json()
for (const a of Array.isArray(assets) ? assets : []) {
  if (a.name === asset) {
    const path = github
      ? `/repos/${repo}/releases/assets/${a.id}`
      : `/repos/${repo}/releases/${release.id}/assets/${a.id}`
    await api(path, { method: 'DELETE' })
    console.log(`Asset ${asset} existant supprimé (re-run).`)
  }
}

// Blob adossé au fichier : le binaire release dépasse 2 Gio, la limite d'un
// Buffer lu par readFileSync. Le Blob est streamé par fetch / FormData.
const size = statSync(binary).size
const blob = await openAsBlob(binary)
let upload
if (github) {
  upload = await fetch(`https://uploads.github.com/repos/${repo}/releases/${release.id}/assets?name=${encodeURIComponent(asset)}`, {
    method: 'POST',
    headers: { ...headers, 'content-type': 'application/octet-stream' },
    body: blob,
  })
} else {
  // API Gitea : multipart, champ « attachment ».
  const form = new FormData()
  form.append('attachment', blob, asset)
  upload = await api(`/repos/${repo}/releases/${release.id}/assets`, { method: 'POST', body: form })
}
if (!upload.ok) throw new Error(`Upload ${asset} : ${upload.status} ${await upload.text()}`)
console.log(`✓ ${asset} (${size} octets) attaché à ${tag}.`)
