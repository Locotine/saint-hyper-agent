export const BRAND_ASSET_PATHS = {
  productionMacIconPng: "assets/prod/black-macos-1024.png",
  // Icon Composer source for the macOS 26 bundle icon. Only a layered ".icon"
  // asset gets the Liquid Glass material; a flat ICNS/PNG never does.
  productionMacIconComposer: "assets/prod/Saint.icon",
  productionMacLegacyIconPng: "assets/prod/black-macos-legacy-1024.png",
  productionLinuxIconPng: "assets/prod/black-universal-1024.png",
  productionWindowsIconIco: "assets/prod/saint-black-windows.ico",
  productionWebFaviconIco: "assets/prod/saint-black-web-favicon.ico",
  productionWebFavicon16Png: "assets/prod/saint-black-web-favicon-16x16.png",
  productionWebFavicon32Png: "assets/prod/saint-black-web-favicon-32x32.png",
  productionWebAppleTouchIconPng: "assets/prod/saint-black-web-apple-touch-180.png",
  developmentWindowsIconIco: "assets/dev/blueprint-windows.ico",
  developmentWebFaviconIco: "assets/dev/blueprint-web-favicon.ico",
  developmentWebFavicon16Png: "assets/dev/blueprint-web-favicon-16x16.png",
  developmentWebFavicon32Png: "assets/dev/blueprint-web-favicon-32x32.png",
  developmentWebAppleTouchIconPng: "assets/dev/blueprint-web-apple-touch-180.png",
} as const;

export interface DesktopIconAssetPaths {
  readonly macIconPng: string;
  readonly macIconComposer: string;
  readonly macLegacyIconPng: string;
  readonly linuxIconPng: string;
  readonly windowsIconIco: string;
}

export function desktopIconAssetPaths(): DesktopIconAssetPaths {
  return {
    macIconPng: BRAND_ASSET_PATHS.productionMacIconPng,
    macIconComposer: BRAND_ASSET_PATHS.productionMacIconComposer,
    macLegacyIconPng: BRAND_ASSET_PATHS.productionMacLegacyIconPng,
    linuxIconPng: BRAND_ASSET_PATHS.productionLinuxIconPng,
    windowsIconIco: BRAND_ASSET_PATHS.productionWindowsIconIco,
  };
}

export interface IconOverride {
  readonly sourceRelativePath: string;
  readonly targetRelativePath: string;
}

export const DEVELOPMENT_ICON_OVERRIDES: ReadonlyArray<IconOverride> = [
  {
    sourceRelativePath: BRAND_ASSET_PATHS.developmentWebFaviconIco,
    targetRelativePath: "dist/client/favicon.ico",
  },
  {
    sourceRelativePath: BRAND_ASSET_PATHS.developmentWebFavicon16Png,
    targetRelativePath: "dist/client/favicon-16x16.png",
  },
  {
    sourceRelativePath: BRAND_ASSET_PATHS.developmentWebFavicon32Png,
    targetRelativePath: "dist/client/favicon-32x32.png",
  },
  {
    sourceRelativePath: BRAND_ASSET_PATHS.developmentWebAppleTouchIconPng,
    targetRelativePath: "dist/client/apple-touch-icon.png",
  },
];

export const PUBLISH_ICON_OVERRIDES: ReadonlyArray<IconOverride> = [
  {
    sourceRelativePath: BRAND_ASSET_PATHS.productionWebFaviconIco,
    targetRelativePath: "dist/client/favicon.ico",
  },
  {
    sourceRelativePath: BRAND_ASSET_PATHS.productionWebFavicon16Png,
    targetRelativePath: "dist/client/favicon-16x16.png",
  },
  {
    sourceRelativePath: BRAND_ASSET_PATHS.productionWebFavicon32Png,
    targetRelativePath: "dist/client/favicon-32x32.png",
  },
  {
    sourceRelativePath: BRAND_ASSET_PATHS.productionWebAppleTouchIconPng,
    targetRelativePath: "dist/client/apple-touch-icon.png",
  },
];
