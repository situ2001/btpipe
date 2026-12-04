class Btpipe < Formula
  desc "Stream macOS system audio to Bluetooth headsets over custom codecs"
  homepage "https://github.com/situ2001/btpipe"
  url "https://github.com/situ2001/btpipe.git",
      revision: "7b3e4ded2d82720b2e971aa21b566fcc095e3196"
  version "0.2.0"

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
    libexec.install bin/"btpipe", "target/hal/BTPipeOutput.driver"
    bin.install_symlink libexec/"btpipe"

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
    assert_match "Usage: btpipe", shell_output("#{bin}/btpipe --help")
  end
end
