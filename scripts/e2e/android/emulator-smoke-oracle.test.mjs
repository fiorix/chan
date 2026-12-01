import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import https from "node:https";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createAndroidMockGateway } from "./android-mock-gateway.mjs";
import {
    EXPECTED_IME_CASES,
    REQUIRED_EMU_RED_VERDICTS,
    REQUIRED_EMU_VERDICTS,
    verifyApkManifestTree,
    verifyApkResourceConfigs,
    verifyEmulatorLedger,
    verifyEmulatorVerdicts,
    verifyPtyByteCapture,
} from "./emulator-smoke-oracle.mjs";
import { createMockTerminalServer } from "./mock-terminal-server.mjs";

const THIS_DIR = dirname(fileURLToPath(import.meta.url));
const ORACLE_BIN = join(THIS_DIR, "emulator-smoke-oracle.mjs");

const GOOD_MANIFEST_TREE = `
N: android=http://schemas.android.com/apk/res/android (line=2)
  E: manifest (line=2)
    A: package="app.chan.android" (Raw: "app.chan.android")
    E: uses-permission (line=3)
      A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.permission.INTERNET" (Raw: "android.permission.INTERNET")
    E: permission (line=4)
      A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION" (Raw: "app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION")
      A: http://schemas.android.com/apk/res/android:protectionLevel(0x01010009)=(type 0x11)0x2
    E: uses-permission (line=5)
      A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION" (Raw: "app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION")
    E: application (line=6)
      A: http://schemas.android.com/apk/res/android:allowBackup(0x01010280)=(type 0x12)0x0
      A: http://schemas.android.com/apk/res/android:debuggable(0x0101000f)=(type 0x12)0xffffffff
      A: http://schemas.android.com/apk/res/android:usesCleartextTraffic(0x010104ec)=(type 0x12)0x0
      A: http://schemas.android.com/apk/res/android:networkSecurityConfig(0x01010527)=@0x7f130001
      A: http://schemas.android.com/apk/res/android:dataExtractionRules(0x0101063e)=@0x7f130000
      E: activity (line=14)
        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.MainActivity" (Raw: "app.chan.android.MainActivity")
        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff
        A: http://schemas.android.com/apk/res/android:windowSoftInputMode(0x0101022b)=(type 0x11)0x10
        E: intent-filter (line=20)
          E: action (line=21)
            A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.intent.action.MAIN" (Raw: "android.intent.action.MAIN")
          E: category (line=22)
            A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.intent.category.LAUNCHER" (Raw: "android.intent.category.LAUNCHER")
      E: activity (line=26)
        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.AuthCallbackActivity" (Raw: "app.chan.android.AuthCallbackActivity")
        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff
        A: http://schemas.android.com/apk/res/android:noHistory(0x0101022d)=(type 0x12)0xffffffff
        E: intent-filter (line=30)
          E: action (line=31)
            A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.intent.action.VIEW" (Raw: "android.intent.action.VIEW")
          E: data (line=34)
            A: http://schemas.android.com/apk/res/android:scheme(0x01010027)="chan" (Raw: "chan")
            A: http://schemas.android.com/apk/res/android:host(0x01010028)="auth" (Raw: "auth")
            A: http://schemas.android.com/apk/res/android:path(0x0101002a)="/callback" (Raw: "/callback")
      E: receiver (line=40)
        A: http://schemas.android.com/apk/res/android:name(0x01010003)="androidx.profileinstaller.ProfileInstallReceiver" (Raw: "androidx.profileinstaller.ProfileInstallReceiver")
        A: http://schemas.android.com/apk/res/android:permission(0x01010006)="android.permission.DUMP" (Raw: "android.permission.DUMP")
        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff
`;

const GOOD_RESOURCES_DUMP = `
Package name=app.chan.android id=7f
  type xml id=13 entryCount=2
    resource 0x7f130000 xml/data_extraction_rules
      () (file) res/xml/data_extraction_rules.xml type=XML
    resource 0x7f130001 xml/network_security_config
      () (file) res/xml/network_security_config.xml type=XML
`;

const GOOD_NETSEC_TREE = `
E: network-security-config (line=2)
  E: base-config (line=3)
    A: cleartextTrafficPermitted=(type 0x12)0x0
    E: trust-anchors (line=4)
      E: certificates (line=5)
        A: src="system" (Raw: "system")
  E: domain-config (line=8)
    A: cleartextTrafficPermitted=(type 0x12)0xffffffff
    E: domain (line=9)
      A: includeSubdomains=(type 0x12)0x0
      T: "127.0.0.1"
    E: domain (line=10)
      A: includeSubdomains=(type 0x12)0x0
      T: "localhost"
`;

const GOOD_BACKUP_TREE = `
E: data-extraction-rules (line=2)
  E: cloud-backup (line=3)
    E: exclude (line=4)
      A: domain="root" (Raw: "root")
      A: path="." (Raw: ".")
    E: exclude (line=5)
      A: domain="file" (Raw: "file")
      A: path="." (Raw: ".")
    E: exclude (line=6)
      A: domain="database" (Raw: "database")
      A: path="." (Raw: ".")
    E: exclude (line=7)
      A: domain="sharedpref" (Raw: "sharedpref")
      A: path="." (Raw: ".")
    E: exclude (line=8)
      A: domain="external" (Raw: "external")
      A: path="." (Raw: ".")
    E: exclude (line=9)
      A: domain="device_root" (Raw: "device_root")
      A: path="." (Raw: ".")
    E: exclude (line=10)
      A: domain="device_file" (Raw: "device_file")
      A: path="." (Raw: ".")
    E: exclude (line=11)
      A: domain="device_database" (Raw: "device_database")
      A: path="." (Raw: ".")
    E: exclude (line=12)
      A: domain="device_sharedpref" (Raw: "device_sharedpref")
      A: path="." (Raw: ".")
  E: device-transfer (line=14)
    E: exclude (line=15)
      A: domain="root" (Raw: "root")
      A: path="." (Raw: ".")
    E: exclude (line=16)
      A: domain="file" (Raw: "file")
      A: path="." (Raw: ".")
    E: exclude (line=17)
      A: domain="database" (Raw: "database")
      A: path="." (Raw: ".")
    E: exclude (line=18)
      A: domain="sharedpref" (Raw: "sharedpref")
      A: path="." (Raw: ".")
    E: exclude (line=19)
      A: domain="external" (Raw: "external")
      A: path="." (Raw: ".")
    E: exclude (line=20)
      A: domain="device_root" (Raw: "device_root")
      A: path="." (Raw: ".")
    E: exclude (line=21)
      A: domain="device_file" (Raw: "device_file")
      A: path="." (Raw: ".")
    E: exclude (line=22)
      A: domain="device_database" (Raw: "device_database")
      A: path="." (Raw: ".")
    E: exclude (line=23)
      A: domain="device_sharedpref" (Raw: "device_sharedpref")
      A: path="." (Raw: ".")
`;

test("verifyApkManifestTree accepts clean debug APK and enforces permissions, flags, component exports, resource refs, and activity contracts", () => {
    const res = verifyApkManifestTree(GOOD_MANIFEST_TREE);
    assert.deepEqual(res.permissions, [
        "android.permission.INTERNET",
        "app.chan.android.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION",
    ]);
    assert.equal(res.debuggable, true);

    assert.throws(() => verifyApkManifestTree(GOOD_MANIFEST_TREE, { requireRelease: true }), /debuggable/);
    const releaseFalse = GOOD_MANIFEST_TREE.replace("debuggable(0x0101000f)=(type 0x12)0xffffffff", "debuggable(0x0101000f)=(type 0x12)0x0");
    assert.equal(verifyApkManifestTree(releaseFalse, { requireRelease: true }).debuggable, false);
    const releaseRef = GOOD_MANIFEST_TREE.replace("debuggable(0x0101000f)=(type 0x12)0xffffffff", "debuggable(0x0101000f)=@0x7f040001");
    assert.throws(() => verifyApkManifestTree(releaseRef, { requireRelease: true }), /debuggable/);

    const missingInternet = GOOD_MANIFEST_TREE.replace(
        /    E: uses-permission \(line=3\)[\s\S]*?"android\.permission\.INTERNET"\)\n/,
        "",
    );
    assert.throws(() => verifyApkManifestTree(missingInternet), /INTERNET permission/);

    const extraPerm = GOOD_MANIFEST_TREE.replace(
        "E: application (line=6)",
        'E: uses-permission (line=5)\n      A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.permission.ACCESS_NETWORK_STATE"\n    E: application (line=6)',
    );
    assert.throws(() => verifyApkManifestTree(extraPerm), /disallowed permission/);

    const extraDeclaredPerm = GOOD_MANIFEST_TREE.replace(
        "E: application (line=6)",
        'E: permission (line=5)\n      A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.EXTRA_PERM"\n      A: http://schemas.android.com/apk/res/android:protectionLevel(0x01010009)=(type 0x11)0x2\n    E: application (line=6)',
    );
    assert.throws(() => verifyApkManifestTree(extraDeclaredPerm), /unexpected permission/);

    const weakenedDynPerm = GOOD_MANIFEST_TREE.replace(
        "protectionLevel(0x01010009)=(type 0x11)0x2",
        "protectionLevel(0x01010009)=(type 0x11)0x0",
    );
    assert.throws(() => verifyApkManifestTree(weakenedDynPerm), /signature protectionLevel/);

    const missingDynDecl = GOOD_MANIFEST_TREE.replace(
        /    E: permission \(line=4\)[\s\S]*?protectionLevel\(0x01010009\)=\(type 0x11\)0x2\n/,
        "",
    );
    assert.throws(() => verifyApkManifestTree(missingDynDecl), /without a matching signature <permission>/);

    assert.throws(
        () => verifyApkManifestTree(GOOD_MANIFEST_TREE.replace("allowBackup(0x01010280)=(type 0x12)0x0", "allowBackup(0x01010280)=(type 0x12)0xffffffff")),
        /allowBackup must be false/,
    );
    assert.throws(
        () =>
            verifyApkManifestTree(
                GOOD_MANIFEST_TREE.replace("usesCleartextTraffic(0x010104ec)=(type 0x12)0x0", "usesCleartextTraffic(0x010104ec)=(type 0x12)0xffffffff"),
            ),
        /usesCleartextTraffic must be false/,
    );
    assert.throws(
        () => verifyApkManifestTree(GOOD_MANIFEST_TREE.replace(/.*networkSecurityConfig.*\n/, "")),
        /missing networkSecurityConfig/,
    );
    assert.throws(
        () => verifyApkManifestTree(GOOD_MANIFEST_TREE.replace(/.*dataExtractionRules.*\n/, "")),
        /missing dataExtractionRules/,
    );

    const addToApp = (snippet) => `${GOOD_MANIFEST_TREE.trimEnd()}\n${snippet}\n`;

    const extraExportedActivity = addToApp(
        '      E: activity (line=50)\n        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.DebugActivity"\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff',
    );
    assert.throws(() => verifyApkManifestTree(extraExportedActivity), /must not export extra activity/);

    const implicitExportedActivity = addToApp(
        '      E: activity (line=50)\n        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.ImplicitActivity"\n        E: intent-filter (line=51)\n          E: action (line=52)\n            A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.intent.action.VIEW"',
    );
    assert.throws(() => verifyApkManifestTree(implicitExportedActivity), /must not export extra activity/);

    const exportedAlias = addToApp(
        '      E: activity-alias (line=50)\n        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.MainAlias"\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff',
    );
    assert.throws(() => verifyApkManifestTree(exportedAlias), /must not export activity-alias/);

    const exportedService = addToApp(
        '      E: service (line=50)\n        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.BgService"\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff',
    );
    assert.throws(() => verifyApkManifestTree(exportedService), /must not export service/);

    const unexportedVpnService = addToApp(
        '      E: service (line=50)\n        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.TunnelService"\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0x0\n        E: intent-filter (line=51)\n          E: action (line=52)\n            A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.net.VpnService"',
    );
    assert.throws(() => verifyApkManifestTree(unexportedVpnService), /must not declare VpnService/);

    const privateProvider = addToApp(
        '      E: provider (line=50)\n        A: http://schemas.android.com/apk/res/android:name(0x01010003)="androidx.startup.InitializationProvider"\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0x0',
    );
    verifyApkManifestTree(privateProvider);

    const exportedProvider = addToApp(
        '      E: provider (line=50)\n        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.LeakProvider"\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff',
    );
    assert.throws(() => verifyApkManifestTree(exportedProvider), /must not export provider/);

    for (const [tag, refVal] of [
        ["activity", "@0x7f040001"],
        ["activity", "(type 0x1)0x7f040001"],
        ["service", "@0x7f040001"],
        ["receiver", "@0x7f040001"],
        ["provider", "@0x7f040001"],
        ["activity-alias", "@0x7f040001"],
    ]) {
        const resRefComponent = addToApp(
            `      E: ${tag} (line=50)\n        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.ResRefComp"\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=${refVal}`,
        );
        assert.throws(() => verifyApkManifestTree(resRefComponent), /must declare boolean android:exported/);
    }

    const unguardedReceiver = GOOD_MANIFEST_TREE.replace(
        'A: http://schemas.android.com/apk/res/android:permission(0x01010006)="android.permission.DUMP" (Raw: "android.permission.DUMP")',
        "",
    );
    assert.throws(() => verifyApkManifestTree(unguardedReceiver), /exported receiver/);

    const unknownDumpReceiver = addToApp(
        '      E: receiver (line=50)\n        A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.CustomReceiver"\n        A: http://schemas.android.com/apk/res/android:permission(0x01010006)="android.permission.DUMP"\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff',
    );
    assert.throws(() => verifyApkManifestTree(unknownDumpReceiver), /exported receiver/);

    assert.throws(
        () => verifyApkManifestTree(GOOD_MANIFEST_TREE.replace("windowSoftInputMode(0x0101022b)=(type 0x11)0x10", "windowSoftInputMode(0x0101022b)=(type 0x11)0x20")),
        /adjustResize/,
    );
    assert.throws(
        () =>
            verifyApkManifestTree(
                GOOD_MANIFEST_TREE.replace(
                    'A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.MainActivity" (Raw: "app.chan.android.MainActivity")\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff',
                    'A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.MainActivity" (Raw: "app.chan.android.MainActivity")\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0x0',
                ),
            ),
        /MainActivity must be exported/,
    );

    assert.throws(
        () => verifyApkManifestTree(GOOD_MANIFEST_TREE.replace("noHistory(0x0101022d)=(type 0x12)0xffffffff", "noHistory(0x0101022d)=(type 0x12)0x0")),
        /noHistory=true/,
    );
    assert.throws(
        () =>
            verifyApkManifestTree(
                GOOD_MANIFEST_TREE.replace(
                    'A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.AuthCallbackActivity" (Raw: "app.chan.android.AuthCallbackActivity")\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0xffffffff',
                    'A: http://schemas.android.com/apk/res/android:name(0x01010003)="app.chan.android.AuthCallbackActivity" (Raw: "app.chan.android.AuthCallbackActivity")\n        A: http://schemas.android.com/apk/res/android:exported(0x01010010)=(type 0x12)0x0',
                ),
            ),
        /AuthCallbackActivity must be exported/,
    );
    assert.throws(
        () => verifyApkManifestTree(GOOD_MANIFEST_TREE.replace('scheme(0x01010027)="chan" (Raw: "chan")', 'scheme(0x01010027)="https" (Raw: "https")')),
        /scheme must be chan/,
    );
    assert.throws(
        () => verifyApkManifestTree(GOOD_MANIFEST_TREE.replace('host(0x01010028)="auth" (Raw: "auth")', 'host(0x01010028)="evil" (Raw: "evil")')),
        /host must be auth/,
    );
    assert.throws(
        () => verifyApkManifestTree(GOOD_MANIFEST_TREE.replace('path(0x0101002a)="/callback" (Raw: "/callback")', 'path(0x0101002a)="/other" (Raw: "/other")')),
        /path must be \/callback/,
    );
    assert.throws(
        () =>
            verifyApkManifestTree(
                GOOD_MANIFEST_TREE.replace(
                    'path(0x0101002a)="/callback" (Raw: "/callback")',
                    'path(0x0101002a)="/callback" (Raw: "/callback")\n            A: http://schemas.android.com/apk/res/android:pathPrefix(0x0101002b)="/callback"',
                ),
            ),
        /must not use pathPrefix/,
    );
    assert.throws(
        () =>
            verifyApkManifestTree(
                GOOD_MANIFEST_TREE.replace(
                    'path(0x0101002a)="/callback" (Raw: "/callback")',
                    'path(0x0101002a)="/callback" (Raw: "/callback")\n            A: http://schemas.android.com/apk/res/android:pathPattern(0x0101002c)="/callback.*"',
                ),
            ),
        /must not use pathPattern/,
    );
    assert.throws(
        () =>
            verifyApkManifestTree(
                GOOD_MANIFEST_TREE.replace(
                    'E: data (line=34)\n            A: http://schemas.android.com/apk/res/android:scheme(0x01010027)="chan" (Raw: "chan")',
                    'E: data (line=33)\n            A: http://schemas.android.com/apk/res/android:scheme(0x01010027)="https"\n          E: data (line=34)\n            A: http://schemas.android.com/apk/res/android:scheme(0x01010027)="chan" (Raw: "chan")',
                ),
            ),
        /pin one exact <data>/,
    );
    assert.throws(
        () =>
            verifyApkManifestTree(
                GOOD_MANIFEST_TREE.replace(
                    "E: intent-filter (line=30)",
                    'E: intent-filter (line=29)\n          E: action (line=29)\n            A: http://schemas.android.com/apk/res/android:name(0x01010003)="android.intent.action.VIEW"\n        E: intent-filter (line=30)',
                ),
            ),
        /exactly one intent-filter/,
    );
});

test("verifyApkResourceConfigs enforces default-only files, network security XML rules, and data extraction rules", () => {
    const trees = {
        "res/xml/network_security_config.xml": GOOD_NETSEC_TREE,
        "res/xml/data_extraction_rules.xml": GOOD_BACKUP_TREE,
    };
    const res = verifyApkResourceConfigs(GOOD_RESOURCES_DUMP, trees);
    assert.equal(res.networkSecurityPath, "res/xml/network_security_config.xml");
    assert.equal(res.dataExtractionPath, "res/xml/data_extraction_rules.xml");

    const qualifiedNetsec = GOOD_RESOURCES_DUMP.replace(
        "() (file) res/xml/network_security_config.xml type=XML",
        "() (file) res/xml/network_security_config.xml type=XML\n      (v28) (file) res/xml-v28/network_security_config.xml type=XML",
    );
    assert.throws(() => verifyApkResourceConfigs(qualifiedNetsec, trees), /expected exactly 1/);

    const qualifiedBackup = GOOD_RESOURCES_DUMP.replace(
        "() (file) res/xml/data_extraction_rules.xml type=XML",
        "() (file) res/xml/data_extraction_rules.xml type=XML\n      (v31) (file) res/xml-v31/data_extraction_rules.xml type=XML",
    );
    assert.throws(() => verifyApkResourceConfigs(qualifiedBackup, trees), /expected exactly 1/);

    const aliasNetsec = GOOD_RESOURCES_DUMP.replace(
        "() (file) res/xml/network_security_config.xml type=XML",
        "() @0x7f130099",
    );
    assert.throws(() => verifyApkResourceConfigs(aliasNetsec, trees), /must be a file, not alias/);

    const aliasBackup = GOOD_RESOURCES_DUMP.replace(
        "() (file) res/xml/data_extraction_rules.xml type=XML",
        "() @0x7f130098",
    );
    assert.throws(() => verifyApkResourceConfigs(aliasBackup, trees), /must be a file, not alias/);

    const withNetsec = (xml) => ({ ...trees, "res/xml/network_security_config.xml": xml });
    const withBackup = (xml) => ({ ...trees, "res/xml/data_extraction_rules.xml": xml });

    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withNetsec(GOOD_NETSEC_TREE.replace('src="system" (Raw: "system")', 'src="user" (Raw: "user")')),
            ),
        /system only/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withNetsec(`${GOOD_NETSEC_TREE}  E: debug-overrides (line=20)\n`),
            ),
        /debug-overrides/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withNetsec(GOOD_NETSEC_TREE.replace("cleartextTrafficPermitted=(type 0x12)0x0", "cleartextTrafficPermitted=(type 0x12)0xffffffff")),
            ),
        /forbid cleartext/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withNetsec(GOOD_NETSEC_TREE.replace(/    E: trust-anchors[\s\S]*?src="system" \(Raw: "system"\)\n/, "")),
            ),
        /system trust-anchors/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withNetsec(
                    GOOD_NETSEC_TREE.replace(
                        'T: "localhost"',
                        'T: "localhost"\n    E: domain-config (line=11)\n      E: domain (line=12)\n        A: includeSubdomains=(type 0x12)0x0\n        T: "127.0.0.1"',
                    ),
                ),
            ),
        /must not nest/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withNetsec(
                    GOOD_NETSEC_TREE.replace(
                        'T: "localhost"',
                        'T: "localhost"\n    E: trust-anchors (line=11)\n      E: certificates (line=12)\n        A: src="user"',
                    ),
                ),
            ),
        /must not override trust-anchors/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withNetsec(GOOD_NETSEC_TREE.replace("includeSubdomains=(type 0x12)0x0", "includeSubdomains=(type 0x12)0xffffffff")),
            ),
        /includeSubdomains=false/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withNetsec(GOOD_NETSEC_TREE.replace('T: "localhost"', 'T: "example.com"')),
            ),
        /only 127\.0\.0\.1 and localhost/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withNetsec(
                    GOOD_NETSEC_TREE.replace(
                        '    E: domain (line=10)\n      A: includeSubdomains=(type 0x12)0x0\n      T: "localhost"\n',
                        "",
                    ),
                ),
            ),
        /only 127\.0\.0\.1 and localhost/,
    );

    assert.throws(
        () => verifyApkResourceConfigs(GOOD_RESOURCES_DUMP, withBackup(GOOD_BACKUP_TREE.replace(/  E: device-transfer[\s\S]*/, ""))),
        /one <device-transfer>/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withBackup(GOOD_BACKUP_TREE.replace("E: cloud-backup (line=3)", 'E: cloud-backup (line=3)\n    E: include (line=3)\n      A: domain="file"\n      A: path="."')),
            ),
        /zero <include> rules/,
    );
    assert.throws(
        () =>
            verifyApkResourceConfigs(
                GOOD_RESOURCES_DUMP,
                withBackup(GOOD_BACKUP_TREE.replace('A: path="." (Raw: ".")', 'A: path="subdir" (Raw: "subdir")')),
            ),
        /missing exclude domain=root/,
    );
    for (const domain of [
        "root",
        "file",
        "database",
        "sharedpref",
        "external",
        "device_root",
        "device_file",
        "device_database",
        "device_sharedpref",
    ]) {
        const missingDomain = GOOD_BACKUP_TREE.replace(
            new RegExp(`    E: exclude \\(line=\\d+\\)\\n      A: domain="${domain}" \\(Raw: "${domain}"\\)\\n      A: path="\\." \\(Raw: "\\."\\)\\n`),
            "",
        );
        assert.throws(
            () => verifyApkResourceConfigs(GOOD_RESOURCES_DUMP, withBackup(missingDomain)),
            new RegExp(`missing exclude domain=${domain}`),
        );
    }
});

test("verifyEmulatorVerdicts requires every Tier 4 verdict, rejects FAIL/PREREQ/nonzero rc, and enforces red probes under liveRedProbes", () => {
    const expectedCore = [
        "emu-apk-manifest",
        "emu-apk-resources",
        "emu-boot-sandbox-proxy",
        "emu-launcher-insets-external-url",
        "emu-gateway-pkce-keystore",
        "emu-relaunch-reconnect",
        "emu-oauth-dismiss-cancel",
        "emu-process-death-signin",
        "emu-wireguard-cookies-fail-closed",
        "emu-back-navigation",
        "emu-keyboard-visibility",
        "emu-ime-byte-capture",
        "emu-chrome-devserver-f1",
        "emu-no-crash",
    ];
    const expectedRed = [
        "emu-red-tampered-oauth-state",
        "emu-red-broken-host-cookie",
        "emu-red-retired-wg-route",
        "emu-red-tampered-keystore",
    ];
    assert.deepEqual(REQUIRED_EMU_VERDICTS, expectedCore);
    assert.deepEqual(REQUIRED_EMU_RED_VERDICTS, expectedRed);

    const corePass = expectedCore.map((v) => `verdict tier4 ${v} 0 PASS ok`).join("\n");
    const allPass = [...expectedCore, ...expectedRed]
        .map((v) => `verdict tier4 ${v} 0 PASS ok`)
        .join("\n");

    const res = verifyEmulatorVerdicts(corePass);
    assert.equal(res.passCount, expectedCore.length);

    const redRes = verifyEmulatorVerdicts(allPass, { liveRedProbes: true });
    assert.equal(redRes.requiredCount, expectedCore.length + expectedRed.length);

    assert.throws(() => verifyEmulatorVerdicts(""), /is empty/);
    assert.throws(() => verifyEmulatorVerdicts("not a verdict line\n"), /zero PASS verdicts/);
    assert.throws(() => verifyEmulatorVerdicts(corePass, { runnerRc: 1 }), /runner exited with rc=1/);
    assert.throws(() => verifyEmulatorVerdicts(corePass, { runnerRc: 2 }), /runner exited with rc=2/);

    assert.throws(
        () => verifyEmulatorVerdicts(corePass, { liveRedProbes: true }),
        /missing required Emulator PASS verdict.*emu-red-tampered-oauth-state/,
    );
    for (const coreName of expectedCore) {
        const droppedCore = expectedCore.filter((x) => x !== coreName)
            .map((v) => `verdict tier4 ${v} 0 PASS ok`)
            .join("\n");
        assert.throws(
            () => verifyEmulatorVerdicts(droppedCore),
            new RegExp(`missing required Emulator PASS verdict.*${coreName}`),
        );
    }
    for (const redName of expectedRed) {
        const droppedOne = [...expectedCore, ...expectedRed.filter((x) => x !== redName)]
            .map((v) => `verdict tier4 ${v} 0 PASS ok`)
            .join("\n");
        assert.throws(
            () => verifyEmulatorVerdicts(droppedOne, { liveRedProbes: true }),
            new RegExp(`missing required Emulator PASS verdict.*${redName}`),
        );
    }

    assert.throws(() => verifyEmulatorVerdicts(`${corePass}\nverdict tier4 extra 1 FAIL boom`), /contain FAIL/);
    assert.throws(() => verifyEmulatorVerdicts(`${corePass}\nverdict tier4 extra 1 FAIL`), /contain FAIL/);
    assert.throws(() => verifyEmulatorVerdicts(`${corePass}\nverdict tier4 extra 2 PREREQ missing`), /contain PREREQ/);
    assert.throws(() => verifyEmulatorVerdicts(`${corePass}\nverdict tier4 extra 2 PREREQ`), /contain PREREQ/);
});

test("emulator-smoke-oracle CLI check-all --live-red-probes rejects missing red-probe verdicts and nonzero runner rc", () => {
    const dir = mkdtempSync(join(tmpdir(), "chan-emu-oracle-cli-"));
    try {
        const coreFile = join(dir, "core.txt");
        const fullFile = join(dir, "full.txt");
        const ledgerFile = join(dir, "ledger.json");
        const ptyFile = join(dir, "pty.jsonl");

        const corePass = REQUIRED_EMU_VERDICTS.map((v) => `verdict tier4 ${v} 0 PASS ok`).join("\n") + "\n";
        const fullPass =
            [...REQUIRED_EMU_VERDICTS, ...REQUIRED_EMU_RED_VERDICTS]
                .map((v) => `verdict tier4 ${v} 0 PASS ok`)
                .join("\n") + "\n";
        writeFileSync(coreFile, corePass);
        writeFileSync(fullFile, fullPass);
        writeFileSync(
            ledgerFile,
            JSON.stringify({
                authorizeCalls: [
                    {
                        redirect_uri: "chan://auth/callback",
                        code_challenge_method: "S256",
                        label: "chan-android @ emu",
                        has_wg_key: true,
                    },
                ],
                redeemCalls: [{ code_present: true, matched: true }],
                entryCalls: [{ path: "/terminal/index.html", devserver_id: "0123456789abcdef0001" }],
                tenantWgHits: 1,
                tenantDirectHits: 0,
                tenantRequests: [{ transport: "wireguard", method: "POST", path: "/_chan/entry" }],
                navigations: [
                    {
                        transport: "wireguard",
                        url: "https://alice--0123456789ab.p1.localtest.me:8443/terminal/index.html?kind=control&w=w-ctrl&lib=lib-e2e001&h=0123456789abcdef0123456789abcdef",
                        params: {
                            kind: "control",
                            w: "w-ctrl",
                            lib: "lib-e2e001",
                            h: "0123456789abcdef0123456789abcdef",
                        },
                        hasHostGateCookie: true,
                        hasHostCsrfCookie: true,
                    },
                ],
            }),
        );
        writeFileSync(
            ptyFile,
            Object.entries(EXPECTED_IME_CASES)
                .map(([k, v]) =>
                    JSON.stringify({
                        case: k,
                        sessionId: k === "O11" ? "pty-u10-2" : "pty-u10-1",
                        hex: Buffer.from(v, "latin1").toString("hex"),
                    }),
                )
                .join("\n") + "\n",
        );

        const out = execFileSync(process.execPath, [ORACLE_BIN, "check-all", fullFile, ledgerFile, ptyFile, "0", "--live-red-probes"], {
            encoding: "utf8",
        });
        assert.match(out, /required 18/);

        assert.throws(
            () =>
                execFileSync(process.execPath, [ORACLE_BIN, "check-all", coreFile, ledgerFile, ptyFile, "0", "--live-red-probes"], {
                    encoding: "utf8",
                    stdio: ["ignore", "pipe", "pipe"],
                }),
            (err) => err.status === 1 && /emu-red-tampered-oauth-state/.test(String(err.stderr)),
        );

        assert.throws(
            () =>
                execFileSync(process.execPath, [ORACLE_BIN, "check-all", fullFile, ledgerFile, ptyFile, "1", "--live-red-probes"], {
                    encoding: "utf8",
                    stdio: ["ignore", "pipe", "pipe"],
                }),
            (err) => err.status === 1 && /runner exited with rc=1/.test(String(err.stderr)),
        );
    } finally {
        rmSync(dir, { recursive: true, force: true });
    }
});

test("verifyEmulatorLedger enforces S256, primary WG key, matched redeems, tunnel-only tenant records matching counters, __Host- cookies, and window params", () => {
    const ctrlNav = {
        transport: "wireguard",
        url: "https://alice--0123456789ab.p1.localtest.me:8443/terminal/index.html?kind=control&w=w-ctrl&lib=lib-e2e001&h=0123456789abcdef0123456789abcdef",
        params: {
            kind: "control",
            w: "w-ctrl",
            lib: "lib-e2e001",
            h: "0123456789abcdef0123456789abcdef",
        },
        hasHostGateCookie: true,
        hasHostCsrfCookie: true,
    };
    const hiddenWsNav = {
        transport: "wireguard",
        url: "https://alice--0123456789ab.p1.localtest.me:8443/api/notes/index.html?w=w-hidden-ws&lib=lib-e2e001&h=0123456789abcdef0123456789abcdef&start=terminal",
        params: {
            w: "w-hidden-ws",
            lib: "lib-e2e001",
            h: "0123456789abcdef0123456789abcdef",
            start: "terminal",
        },
        hasHostGateCookie: true,
        hasHostCsrfCookie: true,
    };
    const termNav = {
        transport: "wireguard",
        url: "https://alice--0123456789ab.p1.localtest.me:8443/terminal/index.html?kind=terminal&w=w-3&lib=lib-e2e001&h=0123456789abcdef0123456789abcdef",
        params: {
            kind: "terminal",
            w: "w-3",
            lib: "lib-e2e001",
            h: "0123456789abcdef0123456789abcdef",
        },
        hasHostGateCookie: true,
        hasHostCsrfCookie: true,
    };
    const goodLedger = {
        authorizeCalls: [
            {
                redirect_uri: "chan://auth/callback",
                code_challenge_method: "S256",
                label: "chan-android @ emu",
                has_wg_key: true,
            },
            {
                redirect_uri: "chan://auth/callback",
                code_challenge_method: "S256",
                label: "chan-android @ emu",
                has_wg_key: false,
            },
        ],
        redeemCalls: [{ code_present: true, matched: true }],
        entryCalls: [{ path: "/terminal/index.html", devserver_id: "0123456789abcdef0001" }],
        tenantWgHits: 1,
        tenantDirectHits: 0,
        tenantRequests: [{ transport: "wireguard", method: "POST", path: "/_chan/entry" }],
        navigations: [ctrlNav, hiddenWsNav, termNav],
    };
    assert.equal(verifyEmulatorLedger(goodLedger).navigationCount, 3);

    assert.throws(() => verifyEmulatorLedger(null), /must be a JSON object/);
    assert.throws(() => verifyEmulatorLedger({ ...goodLedger, authorizeCalls: [] }), /missing authorizeCalls/);
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                authorizeCalls: [{ ...goodLedger.authorizeCalls[0], has_wg_key: false }],
            }),
        /WireGuard public key/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                authorizeCalls: [{ ...goodLedger.authorizeCalls[0], has_wg_key: undefined }],
            }),
        /WireGuard public key/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                authorizeCalls: [{ ...goodLedger.authorizeCalls[0], redirect_uri: "https://evil.example/cb" }],
            }),
        /bad authorize redirect_uri/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                authorizeCalls: [{ ...goodLedger.authorizeCalls[0], code_challenge_method: "plain" }],
            }),
        /PKCE S256/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                authorizeCalls: [
                    goodLedger.authorizeCalls[0],
                    { ...goodLedger.authorizeCalls[1], code_challenge_method: undefined },
                ],
            }),
        /PKCE S256/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                authorizeCalls: [{ ...goodLedger.authorizeCalls[0], label: "chan-ios @ phone" }],
            }),
        /label must start with chan-android/,
    );

    assert.throws(() => verifyEmulatorLedger({ ...goodLedger, redeemCalls: [] }), /missing successful PKCE redeem/);
    assert.throws(
        () => verifyEmulatorLedger({ ...goodLedger, redeemCalls: [{ code_present: true, matched: false }] }),
        /unmatched or forged PKCE redeem/,
    );
    assert.throws(
        () => verifyEmulatorLedger({ ...goodLedger, redeemCalls: [{ code_present: false, matched: true }] }),
        /unmatched or forged PKCE redeem/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                redeemCalls: [
                    { code_present: true, matched: true },
                    { code_present: true, matched: false },
                ],
            }),
        /unmatched or forged PKCE redeem/,
    );

    assert.throws(() => verifyEmulatorLedger({ ...goodLedger, entryCalls: [] }), /missing \/_chan\/entry calls/);
    assert.throws(() => verifyEmulatorLedger({ ...goodLedger, navigations: [] }), /missing remote navigations/);

    assert.throws(() => verifyEmulatorLedger({ ...goodLedger, tenantDirectHits: 1 }), /direct non-WireGuard hits/);
    assert.throws(
        () => verifyEmulatorLedger({ ...goodLedger, tenantDirectHits: undefined }),
        /numeric tenantDirectHits/,
    );
    assert.throws(
        () => verifyEmulatorLedger({ ...goodLedger, tenantWgHits: undefined }),
        /numeric tenantWgHits/,
    );
    assert.throws(
        () => verifyEmulatorLedger({ ...goodLedger, tenantWgHits: 0 }),
        /must match WireGuard tenantRequests count/,
    );
    assert.throws(
        () => verifyEmulatorLedger({ ...goodLedger, tenantWgHits: 2 }),
        /must match WireGuard tenantRequests count/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                tenantWgHits: 1,
                tenantRequests: [
                    { transport: "wireguard", method: "POST", path: "/_chan/entry" },
                    { transport: "wireguard", method: "GET", path: "/api/library/windows" },
                ],
            }),
        /must match WireGuard tenantRequests count/,
    );
    assert.throws(
        () => verifyEmulatorLedger({ ...goodLedger, tenantRequests: [] }),
        /WireGuard tenant POST \/_chan\/entry/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                tenantWgHits: 1,
                tenantDirectHits: 0,
                tenantRequests: [{ transport: "direct", method: "POST", path: "/_chan/entry" }],
            }),
        /non-WireGuard tenant request/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                tenantWgHits: 2,
                tenantDirectHits: 0,
                tenantRequests: [
                    { transport: "wireguard", method: "POST", path: "/_chan/entry" },
                    { transport: "direct", method: "GET", path: "/probe" },
                ],
            }),
        /non-WireGuard tenant request/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                tenantRequests: [{ transport: "wireguard", method: "GET", path: "/_chan/entry" }],
            }),
        /WireGuard tenant POST \/_chan\/entry/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                tenantRequests: [{ transport: "wireguard", method: "POST", path: "/api/library/windows" }],
            }),
        /WireGuard tenant POST \/_chan\/entry/,
    );

    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [{ ...ctrlNav, transport: "direct" }],
            }),
        /must arrive over WireGuard transport/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [{ ...ctrlNav, transport: undefined }],
            }),
        /must arrive over WireGuard transport/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [{ ...ctrlNav, url: "" }],
            }),
        /missing url/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [{ ...ctrlNav, params: { ...ctrlNav.params, w: "" } }],
            }),
        /missing w param/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [{ ...termNav, params: { ...termNav.params, client_name: "leaked" } }],
            }),
        /client_name must be omitted/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [
                    {
                        ...ctrlNav,
                        url: ctrlNav.url.replace("kind=control", "kind=terminal"),
                    },
                ],
            }),
        /control|kind/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [
                    {
                        ...hiddenWsNav,
                        url: hiddenWsNav.url.replace("&start=terminal", ""),
                    },
                ],
            }),
        /start=terminal/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [
                    {
                        ...termNav,
                        url: termNav.url.replace("&h=0123456789abcdef0123456789abcdef", ""),
                    },
                ],
            }),
        /h=|hash|hex/i,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [ctrlNav, { ...termNav, hasHostGateCookie: false }],
            }),
        /__Host-devserver_gate/,
    );
    assert.throws(
        () =>
            verifyEmulatorLedger({
                ...goodLedger,
                navigations: [ctrlNav, { ...termNav, hasHostCsrfCookie: false }],
            }),
        /__Host-devserver_csrf/,
    );
});

test("verifyPtyByteCapture enforces exact bytes, every IME case, stray marker rejection, and per-tab session isolation", () => {
    const expectedIme = {
        GboardTap: "g ",
        O2: "\x121%",
        O3: "hel\x12",
        O5: "ls\r1",
        O7: "\x12",
        O8: "\x12\x12",
        O9: "\x01\x01\x051",
        O11: "\x01\x02",
    };
    assert.deepEqual(EXPECTED_IME_CASES, expectedIme);

    const makeLine = (caseId, value, sessionId = caseId === "O11" ? "pty-u10-2" : "pty-u10-1") =>
        JSON.stringify({ case: caseId, sessionId, hex: Buffer.from(value, "latin1").toString("hex") });

    const goodLines = [
        ...Object.entries(expectedIme).map(([k, v]) => makeLine(k, v)),
        JSON.stringify({ case: "N3-obs", sessionId: "pty-u10-2", hex: "6c73" }),
    ];
    const goodJsonl = goodLines.join("\n");
    const res = verifyPtyByteCapture(goodJsonl);
    assert.equal(res.GboardTap, "6720");
    assert.equal(res.O2, "123125");
    assert.equal(res.O9, "01010531");

    const dataFallbackJsonl = Object.entries(expectedIme)
        .map(([k, v]) => JSON.stringify({ case: k, data: v }))
        .join("\n");
    assert.equal(verifyPtyByteCapture(dataFallbackJsonl).O9, "01010531");

    assert.throws(() => verifyPtyByteCapture(""), /is empty/);

    for (const caseId of Object.keys(expectedIme)) {
        const missingCase = Object.entries(expectedIme)
            .filter(([k]) => k !== caseId)
            .map(([k, v]) => makeLine(k, v))
            .join("\n");
        assert.throws(() => verifyPtyByteCapture(missingCase), new RegExp(`missing case ${caseId}`));
    }

    const truncatedPrefix = goodJsonl.replace('"123125"', '"1231"');
    assert.throws(() => verifyPtyByteCapture(truncatedPrefix), /IME case O2 PTY byte mismatch/);

    const leakedR = goodJsonl.replace('"123125"', JSON.stringify(Buffer.from("\x12r1%", "latin1").toString("hex")));
    assert.throws(() => verifyPtyByteCapture(leakedR), /IME case O2 PTY byte mismatch/);

    const strayBs = goodJsonl.replace(makeLine("O7", "\x12"), makeLine("O7", "\x08\x12"));
    assert.throws(() => verifyPtyByteCapture(strayBs), /IME case O7 PTY byte mismatch/);

    const wrongO9 = goodJsonl.replace(makeLine("O9", "\x01\x01\x051"), makeLine("O9", "\x01\x01\x052"));
    assert.throws(() => verifyPtyByteCapture(wrongO9), /IME case O9 PTY byte mismatch/);

    const brokenTabLatch = goodJsonl.replace(makeLine("O11", "\x01\x02"), makeLine("O11", "\x01b"));
    assert.throws(() => verifyPtyByteCapture(brokenTabLatch), /IME case O11 PTY byte mismatch/);

    const strayCase = `${goodJsonl}\n${JSON.stringify({ case: "unmarked", sessionId: "pty-u10-1", hex: "61" })}`;
    assert.throws(() => verifyPtyByteCapture(strayCase), /unexpected stray case marker/);

    const emptyCase = `${goodJsonl}\n${JSON.stringify({ case: "", sessionId: "pty-u10-1", hex: "61" })}`;
    assert.throws(() => verifyPtyByteCapture(emptyCase), /unexpected stray case marker/);

    assert.throws(
        () => verifyPtyByteCapture(goodJsonl, { allowedExtraCases: [] }),
        /unexpected stray case marker.*"N3-obs"/,
    );

    const missingSessionId = goodJsonl.replace(makeLine("O7", "\x12"), JSON.stringify({ case: "O7", hex: "12" }));
    assert.throws(() => verifyPtyByteCapture(missingSessionId), /missing sessionId/);

    const splitSession = goodJsonl.replace(
        makeLine("O2", "\x121%"),
        `${makeLine("O2", "\x121", "pty-u10-1")}\n${makeLine("O2", "%", "pty-u10-2")}`,
    );
    assert.throws(() => verifyPtyByteCapture(splitSession), /split across multiple PTY sessions/);

    const wrongPrimarySession = goodJsonl.replace(makeLine("O3", "hel\x12", "pty-u10-1"), makeLine("O3", "hel\x12", "pty-u10-2"));
    assert.throws(() => verifyPtyByteCapture(wrongPrimarySession), /arrived on unexpected PTY session/);

    const o11OnPrimarySession = goodJsonl.replace(makeLine("O11", "\x01\x02", "pty-u10-2"), makeLine("O11", "\x01\x02", "pty-u10-1"));
    assert.throws(() => verifyPtyByteCapture(o11OnPrimarySession), /second terminal tab session/);
});

test("android-mock-gateway counts direct vs WireGuard tenant traffic strictly by arrival socket and keeps retired discovery valid", async () => {
    const dir = mkdtempSync(join(tmpdir(), "chan-mock-gw-arrival-"));
    try {
        execFileSync(
            "openssl",
            [
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-keyout",
                join(dir, "k.pem"),
                "-out",
                join(dir, "c.pem"),
            ],
            { stdio: "ignore" },
        );
        const tls = { key: readFileSync(join(dir, "k.pem")), cert: readFileSync(join(dir, "c.pem")) };
        const gw = createAndroidMockGateway({ tls });
        await Promise.all([
            new Promise((r) => gw.identityServer.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.identityServer2.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.identityServer3.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.tenantWgServer.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.tenantDirectServer.listen(0, "127.0.0.1", r)),
            new Promise((r) => gw.controlServer.listen(0, "127.0.0.1", r)),
        ]);

        const httpsGet = (port, path, hostHeader) =>
            new Promise((resolve, reject) => {
                const req = https.request(
                    {
                        hostname: "127.0.0.1",
                        port,
                        path,
                        method: "GET",
                        headers: { host: hostHeader },
                        rejectUnauthorized: false,
                    },
                    (res) => {
                        let body = "";
                        res.on("data", (c) => {
                            body += c;
                        });
                        res.on("end", () => resolve({ status: res.statusCode, body }));
                    },
                );
                req.on("error", reject);
                req.end();
            });

        try {
            const idPort = gw.identityServer.address().port;
            const wgPort = gw.tenantWgServer.address().port;
            const directPort = gw.tenantDirectServer.address().port;

            // Even with wg.active=true, a direct socket hit on a protected host must increment tenantDirectHits.
            gw.state.wg.active = true;
            const ctrl = await httpsGet(directPort, "/_probe/direct-control", `public.localtest.me:${directPort}`);
            assert.equal(ctrl.status, 200);
            assert.equal(gw.state.ledger.directControlHits, 1);
            assert.equal(gw.state.ledger.tenantDirectHits, 0);

            const leakedDirect = await httpsGet(directPort, "/probe", `denied.p2.localtest.me:${directPort}`);
            assert.equal(leakedDirect.status, 200);
            assert.equal(gw.state.ledger.tenantDirectHits, 1);
            assert.equal(gw.state.ledger.tenantWgHits, 0);

            // Even with wg.active=false, a tunnel-socket hit increments tenantWgHits (never tenantDirectHits).
            gw.state.wg.active = false;
            const tunHit = await httpsGet(wgPort, "/probe", `alice--0123456789ab.p1.localtest.me:${directPort}`);
            assert.equal(tunHit.status, 200);
            assert.equal(gw.state.ledger.tenantWgHits, 1);
            assert.equal(gw.state.ledger.tenantDirectHits, 1);

            // Discovery modes p1-and-p2 -> p1-only -> p2-only stay structurally valid (top-level matches ingresses[0]).
            for (const [mode, expectedIds] of [
                ["p1-and-p2", ["p1", "p2"]],
                ["p1-only", ["p1"]],
                ["p2-only", ["p2"]],
            ]) {
                gw.state.faults.ingressMode = mode;
                gw.state.faults.retireIngress = mode === "p2-only";
                const disc = await httpsGet(idPort, "/.well-known/chan-gateway", `localhost:${idPort}`);
                assert.equal(disc.status, 200);
                const doc = JSON.parse(disc.body);
                assert.deepEqual(
                    doc.wireguard.ingresses.map((i) => i.id),
                    expectedIds,
                );
                assert.equal(doc.wireguard.endpoint, doc.wireguard.ingresses[0].endpoint);
                assert.equal(doc.wireguard.public_key, doc.wireguard.ingresses[0].public_key);
            }
            assert.equal(gw.state.ledger.discoveryCalls.length, 3);
        } finally {
            gw.closeAll();
        }
    } finally {
        rmSync(dir, { recursive: true, force: true });
    }
});

test("mock-terminal-server records RFC 6455 WebSocket PTY stdin bytes tagged by marker", async () => {
    const dir = mkdtempSync(join(tmpdir(), "chan-u10-mock-term-"));
    const ptyLog = join(dir, "pty-bytes.jsonl");
    writeFileSync(join(dir, "index.html"), "<!doctype html><html><body>ok</body></html>");
    const { server } = createMockTerminalServer({ distDir: dir, ptyLogFile: ptyLog, surface: "terminal" });
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    const { port } = server.address();
    try {
        const markRes = await fetch(`http://127.0.0.1:${port}/_test/marker`, {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ case: "O2" }),
        });
        assert.equal(markRes.status, 200);

        const ws = new WebSocket(`ws://127.0.0.1:${port}/api/terminal/ws`);
        const received = [];
        await new Promise((resolve, reject) => {
            ws.addEventListener("open", () => {
                ws.send(JSON.stringify({ type: "input", data: "\x12" }));
                ws.send(JSON.stringify({ type: "input", data: "1" }));
                ws.send(JSON.stringify({ type: "input", data: "%" }));
            });
            ws.addEventListener("message", (ev) => {
                received.push(ev.data);
                if (received.length >= 6) resolve();
            });
            ws.addEventListener("error", reject);
            setTimeout(() => resolve(), 1_000);
        });
        ws.close();

        const rawLog = readFileSync(ptyLog, "utf8");
        const parsed = verifyPtyByteCapture(rawLog, { expectedCases: { O2: "\x121%" } });
        assert.equal(parsed.O2, "123125");
    } finally {
        server.close();
        rmSync(dir, { recursive: true, force: true });
    }
});

test("mock-terminal-server devserver surface injects chan-launcher-surface meta and local workspace", async () => {
    const dir = mkdtempSync(join(tmpdir(), "chan-u10-mock-dev-"));
    writeFileSync(join(dir, "index.html"), "<!doctype html><html><head><title>x</title></head><body>ok</body></html>");
    const { server } = createMockTerminalServer({ distDir: dir, surface: "devserver" });
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
    const { port } = server.address();
    try {
        const htmlText = await (await fetch(`http://127.0.0.1:${port}/`)).text();
        assert.match(htmlText, /<meta name="chan-launcher-surface" content="devserver"/);
        assert.match(htmlText, /<meta name="chan-launcher-host-os" content="linux"/);
        const wins = await (await fetch(`http://127.0.0.1:${port}/api/library/windows`)).json();
        assert.deepEqual(wins, []);
        const wss = await (await fetch(`http://127.0.0.1:${port}/api/library/workspaces`)).json();
        assert.equal(wss.length, 1);
        assert.equal(wss[0].library_id, "local");
    } finally {
        server.close();
        rmSync(dir, { recursive: true, force: true });
    }
});
