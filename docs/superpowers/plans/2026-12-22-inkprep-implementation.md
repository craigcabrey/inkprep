---
date: 2026-12-22
tags: [inkprep, plan, rust, deployment]
status: active
---

# `inkprep` Implementation Plan

Reference spec: [`2026-12-22-inkprep-design.md`](../specs/2026-12-22-inkprep-design.md).

## Task 1 — Aura Ink 10" Image-Processing Pipeline (Current)
- Initialize repository, `.gitignore`, design spec, and implementation plan.
- Configure minimal pure-Rust `Cargo.toml` (`image`, `jpeg-encoder`, `kamadak-exif`, `fast_image_resize`, `thiserror`) with optional `heif` feature (`libheif-rs`).
- Implement modules:
  - `src/pipeline/mod.rs`: public types, constants, `process_image`, `prepare_source`, `encode_jpeg_444`.
  - `src/pipeline/decode.rs`: size/pixel limits, HEIC detection (feature-gated `libheif-rs`), EXIF 1–8 auto-orient, warm-white alpha compositing.
  - `src/pipeline/crop.rs`: orientation resolution, manual normalized crop validation/aspect fitting, saliency + skin-tone centroid + center-bias integral-image smart crop, Lanczos3 resize via `fast_image_resize`.
  - `src/pipeline/color.rs`: sRGB <-> linear RGB <-> CIE Lab (D65), smooth skin-tone mask, adaptive exposure/shadow/highlight/S-curve on `L*`, skin-tone-aware vibrance with gentle yellow/mustard correction.
  - `src/pipeline/filter.rs`: fast 5x5 adaptive bilateral denoise, conservative CLAHE (clip ~1.5, bilinear tile blending), thresholded unsharp mask on `L*`.
  - `src/pipeline/preview.rs`: display-only 9-color Spectra 6 Floyd-Steinberg simulation (JPEG q85, 4:4:4).
- Add comprehensive integration tests in `tests/pipeline_tests.rs`.
- Verify `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --release`.

## Task 2 — Auth, `axum` Server & Embedded Mobile-First UI
- Add `axum`, `tokio`, `tower-http`, `serde`, `serde_json`, `jsonwebtoken`, `reqwest`, `tracing` dependencies.
- Implement dual-port server (`:8080` app, `:8081` probes).
- Implement fail-closed Cloudflare Access `Cf-Access-Jwt-Assertion` verifier with cached JWKS refresh and `AUD` check.
- Add concurrency semaphore, request size limits, and endpoints (`/api/process`, `/api/preview`).
- Build embedded mobile-first HTML/CSS/JS UI: single-photo workflow, multi-file queue, client-side store-only ZIP download, drag/zoom crop drawer, and Before / After / E-Ink Preview toggle.

## Task 3 — Container Image & Multi-Arch CI
- Write multi-stage `Dockerfile` (non-root runtime user, optional `--features heif` with `libheif-dev` if version-compatible).
- Add `.github/workflows/ci.yml` for formatting, clippy, tests, and multi-arch GHCR builds (`ghcr.io/craigcabrey/inkprep`).

## Task 4 — Salina k3s GitOps Deployment
- In a temporary worktree of `cluster-config`, add Argo CD app using `app-template` `5.4.0`.
- Configure `external` Traefik v3 ingress for `https://ink.craigcabrey.com` with Cloudflare Access env vars/secrets.
- Verify sync status, health probes, and resource limits.

## Task 5 — End-to-End Verification
- Validate real iPhone JPEG/HEIC portrait & landscape baby photos through the live endpoint.
- Inspect E-Ink Preview toggle vs continuous-tone download (confirm 4:4:4 JPEG, exact 1600x1200 / 1200x1600, no EXIF, no pre-dithering).
- Confirm fail-closed 401/403 behavior without valid `Cf-Access-Jwt-Assertion` header.
- Measure memory footprint and processing latency under concurrent uploads.
