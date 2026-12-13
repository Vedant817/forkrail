// forkrail: keeps a build's file reads under a low open-files limit (openfiles.rs).
//
// Where a process may hold few files open (1,024 in Lambda, the builder's), the project's commands
// preload this file (NODE_OPTIONS=--require) with FORKRAIL_READ_SLOTS set: `fs.promises.readFile`,
// which Rollup and Vite read modules with, then reads that many files at a time at most, and the
// rest wait their turn. Rollup alone would read 1,000 at once, so the next file anything opens
// fails with EMFILE. Nothing else changes, and without FORKRAIL_READ_SLOTS nothing does.
'use strict'
const fs = require('node:fs')
const { syncBuiltinESMExports } = require('node:module')

const slots = Number(process.env.FORKRAIL_READ_SLOTS)
const original = fs.promises.readFile

if (slots > 0 && !original.forkrailSlots) {
  let reading = 0
  const waiting = []
  const take = () => (reading < slots ? (reading++, Promise.resolve()) : new Promise((go) => waiting.push(go)))
  // A slot goes to the next read waiting, or back.
  const give = () => {
    const next = waiting.shift()
    if (next) next()
    else reading--
  }
  const readFile = function readFile(...args) {
    return take()
      .then(() => original.apply(this, args))
      .finally(give)
  }
  readFile.forkrailSlots = slots
  fs.promises.readFile = readFile
  // ES modules that import it (`import { readFile } from 'node:fs/promises'`, or the namespace, as
  // Rollup does) get this one too.
  syncBuiltinESMExports()
}
