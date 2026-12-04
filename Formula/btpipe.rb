class Btpipe < Formula
  desc "Stream macOS system audio to Bluetooth headsets over custom codecs"
  homepage "https://github.com/situ2001/btpipe"
  url "https://github.com/situ2001/btpipe.git",
      revision: "330700097ebbf7405a7a0acb4665d405e625c1c9"
  version "0.2.0"

  bottle do
    root_url "file://#{File.expand_path("../Bottles", __dir__)}"
    rebuild 1
    sha256 cellar: :any_skip_relocation, arm64_sequoia: "915e11d596b566bc70d599ec1846aa4a7130d06d7a3cd132e9148a85f2e9ccad"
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
