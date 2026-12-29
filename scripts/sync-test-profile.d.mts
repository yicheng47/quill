export type PackBuildVariant = "standard" | "macos_nightly_icloud" | "macos_sync_test";

export interface ProvisioningProfilePolicy {
  readonly variant: PackBuildVariant;
  readonly productName: string;
  readonly bundleId: string;
  readonly teamId: string;
  readonly icloudContainerId: string;
}

export interface ProvisioningProfileMetadata {
  expirationDate: string | null;
  platforms: string[];
  developerCertificateCount: number;
  developerCertificateSha256s?: string[];
  entitlements: Record<string, string | boolean | number | string[]>;
}

export const STANDARD_BINARY_IDENTITY_MARKER: string;
export const NIGHTLY_ICLOUD_BINARY_IDENTITY_MARKER: string;
export const SYNC_TEST_BINARY_IDENTITY_MARKER: string;
export const STANDARD_MAIN_BUNDLE_MARKER: string;
export const NIGHTLY_ICLOUD_MAIN_BUNDLE_MARKER: string;
export const SYNC_TEST_MAIN_BUNDLE_MARKER: string;
export const STANDARD_PROFILE_POLICY: ProvisioningProfilePolicy;
export const MACOS_NIGHTLY_ICLOUD_PROFILE_POLICY: ProvisioningProfilePolicy;
export const SYNC_TEST_PROFILE_POLICY: ProvisioningProfilePolicy;

export function assertBinaryBuildVariant(
  binaryPath: string,
  expectedVariant: PackBuildVariant,
): void;

export function assertMainBundleContentVariant(
  content: string,
  expectedVariant: PackBuildVariant,
  label?: string,
): void;

export function validateProvisioningProfileMetadata(
  meta: ProvisioningProfileMetadata,
  policy: ProvisioningProfilePolicy,
  now?: Date,
): void;

export function decodeProvisioningProfileMetadata(
  profilePath: string,
): ProvisioningProfileMetadata;

export function validateProvisioningProfileFile(
  profilePath: string,
  policy: ProvisioningProfilePolicy,
  now?: Date,
): ProvisioningProfileMetadata;

export function assertLeafCertificateInProfile(
  leafSha256: string,
  profileMeta: ProvisioningProfileMetadata,
  label?: string,
): void;

export function extractSignedLeafCertificateSha256(targetPath: string): string;

export function sha256File(filePath: string): string;

export function verifySignedMacBundle(options: {
  appDir: string;
  variant?: PackBuildVariant;
  sourceProfilePath?: string;
}): {
  bundleId: string;
  teamId: string;
  helperCount: number;
  restrictedEntitlements: Record<string, string | string[]>;
};
