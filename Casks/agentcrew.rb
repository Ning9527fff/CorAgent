cask "agentcrew" do
  arch arm: "aarch64", intel: "x64"

  version "0.1.54"
  sha256 :no_check

  url "https://github.com/Ning9527fff/AgentCrew/releases/download/v#{version}/AgentCrew_#{version}_#{arch}.app.zip"
  name "AgentCrew"
  desc "Local multi-AI-agent collaboration desktop workspace"
  homepage "https://github.com/Ning9527fff/AgentCrew"

  depends_on macos: ">= :monterey"

  app "AgentCrew.app"

  postflight do
    system_command "/usr/bin/xattr",
                   args: ["-cr", "#{appdir}/AgentCrew.app"],
                   sudo: false
  end

  zap trash: [
    "~/Library/Application Support/local.agentcrew.desktop",
    "~/Library/Caches/local.agentcrew.desktop",
    "~/Library/Preferences/local.agentcrew.desktop.plist",
    "~/Library/Saved Application State/local.agentcrew.desktop.savedState",
  ]
end
