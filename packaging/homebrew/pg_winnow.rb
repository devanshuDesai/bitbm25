# For a tap. url and sha256 name a release tarball, filled in when one is tagged.
class PgWinnow < Formula
  desc "Exact-BM25 full-text search index for PostgreSQL"
  homepage "https://github.com/devanshuDesai/pg_winnow"
  url "https://github.com/devanshuDesai/pg_winnow/archive/refs/tags/v0.1.1.tar.gz"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/devanshuDesai/pg_winnow.git", branch: "main"

  depends_on "rust" => :build
  depends_on "postgresql@17" => [:build, :test]
  depends_on "postgresql@18" => [:build, :test]

  uses_from_macos "llvm" => :build # libclang, for pgrx's bindings

  def postgresqls
    deps.map(&:to_formula).sort_by(&:version).filter { |f| f.name.start_with?("postgresql@") }
  end

  def install
    system "cargo", "install", "cargo-pgrx", "--version", "0.20.1", "--locked", "--root", buildpath/"pgrx"
    ENV.prepend_path "PATH", buildpath/"pgrx/bin"
    ENV["PGRX_HOME"] = buildpath/"pgrx-home"

    postgresqls.each do |postgresql|
      major = postgresql.version.major.to_s
      pg_config = postgresql.opt_bin/"pg_config"
      system "cargo", "pgrx", "init", "--pg#{major}", pg_config
      system "sh", "packaging/build.sh", major, pg_config
      out = Dir["packaging/out/#{major}-*"].first
      dir = ->(name) { "#{out}#{Utils.safe_popen_read(pg_config, "--#{name}").chomp}" }
      (lib/postgresql.name).install Dir["#{dir.call("pkglibdir")}/*"]
      (share/postgresql.name/"extension").install Dir["#{dir.call("sharedir")}/extension/*"]
      (doc/postgresql.name).install Dir["#{dir.call("docdir")}/extension/pg_winnow/*"]
    end
    pkgshare.install "packaging/smoke.sh"
  end

  test do
    ENV["TMPDIR"] = testpath
    postgresqls.each do |postgresql|
      system "sh", pkgshare/"smoke.sh", postgresql.opt_bin/"pg_config", free_port.to_s
    end
  end
end
