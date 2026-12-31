# Third-Party Notices (`apps/desktop-pet`)

All first-party source code inside `apps/desktop-pet/` is licensed under the MIT License (see repository root `LICENSE`).

## Live2D Cubism 4 Core & Sample Model (Fetched Locally, Not Committed)

Running `scripts/fetch-live2d-assets.ps1` downloads the following third-party assets locally into `public/live2d-assets/` (git-ignored):

1. **Live2D Cubism Core for Web (`live2dcubismcore.min.js`)**
   - Copyright (c) Live2D Inc.
   - Governed by the Live2D Proprietary Software License Agreement (<https://www.live2d.com/eula/live2d-proprietary-software-license-agreement_en.html>).
2. **Live2D Official Sample Model (`Hiyori`)**
   - Copyright (c) Live2D Inc.
   - Governed by the Live2D Free Material License Agreement (<https://www.live2d.com/eula/live2d-free-material-license-agreement_en.html>).

Users may also import any custom Cubism 4 `.model3.json` model package from local disk at runtime via the pet toolbar or system tray.

## Open-Source Dependencies

- **Tauri v2** (MIT / Apache-2.0)
- **PixiJS v6** (MIT)
- **pixi-live2d-display** (MIT)
- **React & Vite** (MIT)
