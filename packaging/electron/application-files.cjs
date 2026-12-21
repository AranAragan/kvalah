// The app package and source syntax check use the same file patterns.
module.exports=[
  '*.mjs','*.cjs','package.json','LICENSE','LICENSE-MIT','public/**/*',
  'offload/compute/model-deadline.mjs','offload/LICENSE','offload/LICENSE-MIT',
  'rust/desktop/backend.mjs','rust/desktop/ownership.mjs',
  // Compute ships the sidecar and smoke fixture, without its tests or weights.
  'compute/**/*','!compute/python/tests/**','!**/__pycache__/**','!**/*.pyc',
  '!electron-builder.cjs','!test/**','!scripts/**','!docs/**','!packaging/**',
  // Only the Node PDF build is used. The optional native canvas is excluded.
  '!node_modules/@napi-rs/**',
  '!node_modules/pdfjs-dist/{web,build,image_decoders,types,wasm,iccs}/**',
  '!node_modules/pdfjs-dist/legacy/{web,image_decoders}/**',
  '!**/*.map','!**/*.d.ts','!**/*.d.mts'
];
