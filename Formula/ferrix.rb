class Ferrix < Formula
  desc "High-performance web server and reverse proxy written in Rust, inspired by nginx"
  homepage "https://github.com/arthurlunkes/ferrix"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/arthurlunkes/ferrix/releases/download/v0.3.0/ferrix-v0.3.0-aarch64-apple-darwin.tar.gz"
      sha256 "962d0cc0b0b56260b2e3fef90ead25eec5e9fdf03c150e140c58e12459a4dbc6"
    end
    on_intel do
      url "https://github.com/arthurlunkes/ferrix/releases/download/v0.3.0/ferrix-v0.3.0-x86_64-apple-darwin.tar.gz"
      sha256 "9cb1c6d7c918935256e0baf2fd20e201838c24211c4c88e3084349eb6515dab4"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/arthurlunkes/ferrix/releases/download/v0.3.0/ferrix-v0.3.0-aarch64-unknown-linux-musl.tar.gz"
      sha256 "799cc582b9e45f966ea813e563c2cdc17560314954d8e56663cc8cc8aed9e632"
    end
    on_intel do
      url "https://github.com/arthurlunkes/ferrix/releases/download/v0.3.0/ferrix-v0.3.0-x86_64-unknown-linux-musl.tar.gz"
      sha256 "9692bf4cc9cce32f900fb40f79f943e34bf78270a70f703572a095bb0fcea691"
    end
  end

  def install
    bin.install "ferrix"
    (pkgshare/"dashboard").install Dir["ui/*"]
    doc.install "ferrix.example.yaml"
  end

  def post_install
    (etc/"ferrix").mkpath
  end

  service do
    run [opt_bin/"ferrix", "run", "--config", etc/"ferrix/ferrix.yaml"]
    environment_variables FERRIX_SUPERVISOR: "0"
    keep_alive true
    log_path var/"log/ferrix.log"
    error_log_path var/"log/ferrix.log"
  end

  def caveats
    <<~EOS
      Start Ferrix in the background with:
        brew services start ferrix
      Its configuration is written on the first start to:
        #{etc}/ferrix/ferrix.yaml
      Run it by hand with:
        ferrix run --config #{etc}/ferrix/ferrix.yaml
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/ferrix --version")
  end
end
