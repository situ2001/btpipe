class LdacMac < Formula
  desc "Stream macOS system audio to Bluetooth headsets using LDAC"
  homepage "https://github.com/situ2001/ldac-mac"
  url "https://github.com/situ2001/ldac-mac.git",
      revision: "7b3e4ded2d82720b2e971aa21b566fcc095e3196"
  version "0.2.0"

  bottle do
    root_url "file://#{File.expand_path("../Bottles", __dir__)}"
    rebuild 1
    sha256 cellar: :any_skip_relocation, arm64_sequoia: "b82b76146a7f66c928be2efad549d34a7c8839d45366e8096953bfc394b51629"
  end

  depends_on "rust" => :build
  depends_on arch: :arm64
  depends_on macos: :sequoia

  def fetch
    system "cargo", "fetch", *std_cargo_fetch_args
    system "cargo", "fetch", *std_cargo_fetch_args, "--manifest-path", "driver/Cargo.toml"
  end

  def install
    system "cargo", "install", *std_cargo_args
    ENV["CARGO_NET_OFFLINE"] = "true"
    system "bash", "scripts/build-hal.sh"
    libexec.install bin/"ldac-mac", "target/hal/LDACMacOutput.driver"
    bin.install_symlink libexec/"ldac-mac"

    notices = pkgshare/"licenses"
    (notices/"libldac").install "vendor/libldac/LICENSE", "vendor/libldac/NOTICE"

    packages = ["Cargo.toml", "driver/Cargo.toml"].flat_map do |manifest|
      metadata = JSON.parse(Utils.safe_popen_read(
        "cargo", "metadata", "--format-version", "1", "--locked", "--offline",
        "--filter-platform", "aarch64-apple-darwin", "--manifest-path", manifest
      ))
      metadata.fetch("packages")
    end
    packages.uniq { |package| package.fetch("id") }.each do |package|
      next if package["source"].nil?

      crate = Pathname(package.fetch("manifest_path")).dirname
      files = crate.children.select do |file|
        file.basename.to_s.match?(/\A(?:licen[cs]es?|copying|notice|copyright)(?:[._-]|\z)/i)
      end
      next if files.empty?

      destination = notices/"#{package.fetch("name")}-#{package.fetch("version")}"
      destination.mkpath
      FileUtils.cp files, destination
    end
  end

  test do
    assert_match "Usage: ldac-mac", shell_output("#{bin}/ldac-mac --help")
  end
end
