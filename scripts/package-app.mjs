import { execFileSync, execSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const rootDir = process.cwd();
const releasesDir = path.join(rootDir, "releases");
fs.mkdirSync(releasesDir, { recursive: true });

function copyBundledMacosDmgs(dmgDir, targetDir) {
  if (!fs.existsSync(dmgDir)) {
    return;
  }
  const dmgs = fs.readdirSync(dmgDir).filter((name) => name.endsWith(".dmg"));
  for (const file of dmgs) {
    const dest = path.join(targetDir, file);
    fs.rmSync(dest, { force: true });
    fs.copyFileSync(path.join(dmgDir, file), dest);
    console.log(`[AgentCrew] 已更新 macOS 安装包: ${dest}`);
  }
}

if (process.platform === "darwin") {
  execSync("npx tauri build --config src-tauri/tauri.macos.conf.json", {
    stdio: "inherit",
  });

  const tauriConfPath = path.join(rootDir, "src-tauri/tauri.conf.json");
  const { version } = JSON.parse(fs.readFileSync(tauriConfPath, "utf8"));
  const arch = process.arch === "arm64" ? "aarch64" : "x64";
  const hasCommercialIdentity = Boolean(
    process.env.APPLE_SIGNING_IDENTITY &&
      process.env.APPLE_SIGNING_IDENTITY.trim().length > 0,
  );

  const srcApp = path.join(
    rootDir,
    "src-tauri/target/release/bundle/macos/AgentCrew.app",
  );
  if (!hasCommercialIdentity) {
    console.log(
      "\n[AgentCrew] 未设置 APPLE_SIGNING_IDENTITY，正在执行本地 Ad-hoc 深度签名与严格校验...",
    );
    execFileSync("xattr", ["-cr", srcApp], { stdio: "inherit" });
    execFileSync("codesign", ["--force", "--deep", "--sign", "-", srcApp], {
      stdio: "inherit",
    });
  }
  execFileSync("codesign", ["--verify", "--deep", "--strict", srcApp], {
    stdio: "inherit",
  });

  const destApp = path.join(releasesDir, "AgentCrew.app");
  fs.rmSync(destApp, { recursive: true, force: true });
  execFileSync("ditto", [srcApp, destApp], { stdio: "inherit" });
  console.log(`\n[AgentCrew] 已更新 macOS 应用: ${destApp}`);

  const destZip = path.join(
    releasesDir,
    `AgentCrew_${version}_${arch}.app.zip`,
  );
  fs.rmSync(destZip, { force: true });
  execFileSync(
    "ditto",
    ["-c", "-k", "--sequesterRsrc", "--keepParent", srcApp, destZip],
    { stdio: "inherit" },
  );
  console.log(`[AgentCrew] 已更新 macOS 压缩包: ${destZip}`);

  const dmgDir = path.join(rootDir, "src-tauri/target/release/bundle/dmg");
  if (!hasCommercialIdentity) {
    const destDmg = path.join(releasesDir, `AgentCrew_${version}_${arch}.dmg`);
    const dmgStageDir = fs.mkdtempSync(
      path.join(os.tmpdir(), "agentcrew-dmg-"),
    );
    try {
      execFileSync("ditto", [srcApp, path.join(dmgStageDir, "AgentCrew.app")], {
        stdio: "inherit",
      });
      fs.symlinkSync("/Applications", path.join(dmgStageDir, "Applications"));
      fs.rmSync(destDmg, { force: true });
      execFileSync(
        "hdiutil",
        [
          "create",
          "-volname",
          "AgentCrew",
          "-srcfolder",
          dmgStageDir,
          "-ov",
          "-format",
          "UDZO",
          destDmg,
        ],
        { stdio: "inherit" },
      );
      console.log(
        `[AgentCrew] 已重制含有效 Ad-hoc 捆绑签名的 macOS 安装包: ${destDmg}`,
      );
    } catch (cause) {
      fs.rmSync(destDmg, { force: true });
      console.warn(
        `[AgentCrew] hdiutil 重制 .dmg 不可用（${cause instanceof Error ? cause.message : String(cause)}），回退拷贝 bundle/dmg 产物。`,
      );
      copyBundledMacosDmgs(dmgDir, releasesDir);
    } finally {
      fs.rmSync(dmgStageDir, { recursive: true, force: true });
    }
  } else {
    copyBundledMacosDmgs(dmgDir, releasesDir);
  }
} else if (process.platform === "win32") {
  execSync("npx tauri build", { stdio: "inherit" });
  const nsisDir = path.join(rootDir, "src-tauri/target/release/bundle/nsis");
  const installers = fs
    .readdirSync(nsisDir)
    .filter((name) => name.endsWith(".exe"));
  for (const file of installers) {
    const dest = path.join(releasesDir, file);
    fs.rmSync(dest, { force: true });
    fs.copyFileSync(path.join(nsisDir, file), dest);
    console.log(`\n[AgentCrew] 已更新 Windows 安装包: ${dest}`);
  }
} else {
  execSync("npx tauri build", { stdio: "inherit" });
  console.log(`\n[AgentCrew] 构建完成，产物位于 src-tauri/target/release/bundle/`);
}
