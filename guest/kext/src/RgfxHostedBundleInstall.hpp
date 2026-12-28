/*
 * RgfxHostedBundleInstall.hpp — Graft-free arm64e boot-time installer for
 * /Library/GPUBundles/reims-graphics.bundle under hosted Stambha/WHPX.
 */
#pragma once

#if defined(RGFX_HOSTED_ARM64) && RGFX_HOSTED_ARM64
void rgfxStartHostedBundleInstaller();
#endif
