# Spec for the standalone chan CLI + devserver, built offline from the
# vendored source tarball (packaging/distros/mkdist). The build tooling
# (.copr/Makefile, copr/build-srpm.sh) rewrites %%upstream_version below from
# the workspace Cargo.toml before rpmbuild, so the committed value is a
# fallback, not a pin to maintain.

# The release profile already strips symbols (workspace [profile.release]
# strip); there is no debuginfo to extract.
%global debug_package %{nil}

# Upstream semver may carry a -rcN prerelease; RPM's Version grammar
# reserves '-', so it maps to '~' (which sorts before the final release).
%global upstream_version 0.138.0

Name:           chan
Version:        %(echo %{upstream_version} | tr - '~')
Release:        1%{?dist}
Summary:        Supercharged terminal emulator, headless server and CLI
License:        Apache-2.0
URL:            https://chan.app
Source0:        chan-vendored-%{upstream_version}.tar.xz
ExclusiveArch:  x86_64 aarch64

# Cargo resolves offline through the in-tarball .cargo/config.toml ->
# vendor/ redirect; the web bundles are prebuilt in the tarball, so no
# nodejs at build time. gcc/gcc-c++ compile the bundled C bits (ring,
# SQLite amalgamation, zstd).
BuildRequires:  rust >= 1.95
BuildRequires:  cargo
BuildRequires:  gcc
BuildRequires:  gcc-c++
BuildRequires:  systemd-rpm-macros

# The devserver's service mode (`chan devserver start --service=systemd`) drives
# systemctl/loginctl; the binary itself needs only glibc.
Requires:       systemd

%description
chan is a supercharged terminal emulator: scriptable from the shell,
the keyboard and the mouse; the same locally and on remote machines; a
multiplexer of its own plus tmux control mode. It turns any directory
into a workspace with search, a Markdown editor, a file browser, a
graph and a dashboard as tiling tabs and panes. This package is the
headless server and command line.

%prep
%autosetup -n chan-%{upstream_version}

%build
export CARGO_HOME="$PWD/.cargo-home"
export CHAN_PACKAGED=rpm
cargo build --release --frozen -p chan

%install
install -Dm755 target/release/chan %{buildroot}%{_bindir}/chan
# The binary dispatches the `cs` CLI when invoked through a cs name, opens a
# path in a window as chan-files or chan-edit, and asks a running desktop for
# a terminal window as chan-term (argv0).
ln -s chan %{buildroot}%{_bindir}/cs
ln -s chan %{buildroot}%{_bindir}/chan-files
ln -s chan %{buildroot}%{_bindir}/chan-edit
ln -s chan %{buildroot}%{_bindir}/chan-term
install -Dm644 packaging/distros/shared/chan-devserver.service \
    %{buildroot}%{_userunitdir}/chan-devserver.service

%post
%systemd_user_post chan-devserver.service

%preun
%systemd_user_preun chan-devserver.service

%files
%license LICENSE
%doc README.md CHANGELOG.md
%{_bindir}/chan
%{_bindir}/cs
%{_bindir}/chan-files
%{_bindir}/chan-edit
%{_bindir}/chan-term
%{_userunitdir}/chan-devserver.service

%changelog
* Wed Dec 09 2026 Alexandre Fiori <fiorix@gmail.com> - 0.138.0-1
- Update to 0.138.0.

* Wed Dec 02 2026 Alexandre Fiori <fiorix@gmail.com> - 0.137.0-1
- Update to 0.137.0.

* Sun Nov 29 2026 Alexandre Fiori <fiorix@gmail.com> - 0.136.0-1
- Update to 0.136.0.

* Fri Nov 27 2026 Alexandre Fiori <fiorix@gmail.com> - 0.135.0-1
- Update to 0.135.0.

* Tue Nov 24 2026 Alexandre Fiori <fiorix@gmail.com> - 0.134.0-1
- Update to 0.134.0.

* Sun Nov 22 2026 Alexandre Fiori <fiorix@gmail.com> - 0.133.0-1
- Update to 0.133.0.

* Thu Nov 19 2026 Alexandre Fiori <fiorix@gmail.com> - 0.132.0-1
- Update to 0.132.0.

* Mon Nov 16 2026 Alexandre Fiori <fiorix@gmail.com> - 0.131.0-1
- Update to 0.131.0.

* Sat Nov 14 2026 Alexandre Fiori <fiorix@gmail.com> - 0.130.0-1
- Update to 0.130.0.

* Fri Nov 13 2026 Alexandre Fiori <fiorix@gmail.com> - 0.129.0-1
- Update to 0.129.0.

* Thu Nov 12 2026 Alexandre Fiori <fiorix@gmail.com> - 0.128.0-1
- Update to 0.128.0.

* Tue Nov 10 2026 Alexandre Fiori <fiorix@gmail.com> - 0.127.0-1
- Update to 0.127.0.

* Sun Nov 08 2026 Alexandre Fiori <fiorix@gmail.com> - 0.126.0-1
- Update to 0.126.0.

* Sat Nov 07 2026 Alexandre Fiori <fiorix@gmail.com> - 0.125.0-1
- Update to 0.125.0.

* Thu Nov 05 2026 Alexandre Fiori <fiorix@gmail.com> - 0.124.0-1
- Update to 0.124.0.

* Tue Nov 03 2026 Alexandre Fiori <fiorix@gmail.com> - 0.123.0-1
- Update to 0.123.0.

* Mon Nov 02 2026 Alexandre Fiori <fiorix@gmail.com> - 0.122.0-1
- Update to 0.122.0.

* Mon Nov 02 2026 Alexandre Fiori <fiorix@gmail.com> - 0.121.0-1
- Update to 0.121.0.

* Sun Nov 01 2026 Alexandre Fiori <fiorix@gmail.com> - 0.120.1-1
- Update to 0.120.1.

* Sun Nov 01 2026 Alexandre Fiori <fiorix@gmail.com> - 0.120.0-1
- Update to 0.120.0.

* Sat Oct 31 2026 Alexandre Fiori <fiorix@gmail.com> - 0.119.0-1
- Update to 0.119.0.

* Sat Oct 31 2026 Alexandre Fiori <fiorix@gmail.com> - 0.118.0-1
- Update to 0.118.0.

* Sat Oct 31 2026 Alexandre Fiori <fiorix@gmail.com> - 0.117.1-1
- Update to 0.117.1.

* Sat Oct 31 2026 Alexandre Fiori <fiorix@gmail.com> - 0.117.0-1
- Update to 0.117.0.

* Fri Oct 30 2026 Alexandre Fiori <fiorix@gmail.com> - 0.116.0-1
- Update to 0.116.0.

* Thu Oct 29 2026 Alexandre Fiori <fiorix@gmail.com> - 0.115.0-1
- Update to 0.115.0.

* Wed Oct 28 2026 Alexandre Fiori <fiorix@gmail.com> - 0.114.0-1
- Update to 0.114.0.

* Tue Oct 27 2026 Alexandre Fiori <fiorix@gmail.com> - 0.113.0-1
- Update to 0.113.0.

* Tue Oct 27 2026 Alexandre Fiori <fiorix@gmail.com> - 0.112.0-1
- Update to 0.112.0.

* Mon Oct 26 2026 Alexandre Fiori <fiorix@gmail.com> - 0.111.0-1
- Update to 0.111.0.

* Sun Oct 25 2026 Alexandre Fiori <fiorix@gmail.com> - 0.110.0-1
- Update to 0.110.0.

* Sat Oct 24 2026 Alexandre Fiori <fiorix@gmail.com> - 0.109.0-1
- Update to 0.109.0.

* Wed Oct 21 2026 Alexandre Fiori <fiorix@gmail.com> - 0.108.0-1
- Update to 0.108.0.

* Sat Oct 17 2026 Alexandre Fiori <fiorix@gmail.com> - 0.107.0-1
- Update to 0.107.0.

* Thu Oct 15 2026 Alexandre Fiori <fiorix@gmail.com> - 0.106.0-1
- Update to 0.106.0.

* Sun Oct 11 2026 Alexandre Fiori <fiorix@gmail.com> - 0.105.0-1
- Update to 0.105.0.

* Fri Oct 09 2026 Alexandre Fiori <fiorix@gmail.com> - 0.104.0-1
- Update to 0.104.0.

* Wed Oct 07 2026 Alexandre Fiori <fiorix@gmail.com> - 0.103.0-1
- Update to 0.103.0.

* Mon Oct 05 2026 Alexandre Fiori <fiorix@gmail.com> - 0.102.0-1
- Update to 0.102.0.

* Fri Oct 02 2026 Alexandre Fiori <fiorix@gmail.com> - 0.101.0-1
- Update to 0.101.0.

* Wed Sep 23 2026 Alexandre Fiori <fiorix@gmail.com> - 0.100.0-1
- Update to 0.100.0.

* Sat Sep 19 2026 Alexandre Fiori <fiorix@gmail.com> - 0.99.0-1
- Update to 0.99.0.

* Tue Aug 25 2026 Alexandre Fiori <fiorix@gmail.com> - 0.98.0-1
- Update to 0.98.0.

* Mon Aug 24 2026 Alexandre Fiori <fiorix@gmail.com> - 0.97.0-1
- Update to 0.97.0.
* Sun Aug 23 2026 Alexandre Fiori <fiorix@gmail.com> - 0.96.0-1
- Update to 0.96.0.
* Sat Aug 22 2026 Alexandre Fiori <fiorix@gmail.com> - 0.95.1-1
- Update to 0.95.1.
* Fri Aug 21 2026 Alexandre Fiori <fiorix@gmail.com> - 0.95.0-1
- Update to 0.95.0.
* Wed Aug 19 2026 Alexandre Fiori <fiorix@gmail.com> - 0.94.0-1
- Update to 0.94.0.
* Tue Aug 18 2026 Alexandre Fiori <fiorix@gmail.com> - 0.93.0-1
- Update to 0.93.0.
* Mon Aug 17 2026 Alexandre Fiori <fiorix@gmail.com> - 0.92.0-1
- Update to 0.92.0.

* Sun Aug 16 2026 Alexandre Fiori <fiorix@gmail.com> - 0.91.0-1
- Update to 0.91.0.

* Fri Aug 14 2026 Alexandre Fiori <fiorix@gmail.com> - 0.90.0-1
- Update to 0.90.0.

* Wed Aug 12 2026 Alexandre Fiori <fiorix@gmail.com> - 0.89.0-1
- Update to 0.89.0.

* Mon Aug 10 2026 Alexandre Fiori <fiorix@gmail.com> - 0.88.0-1
- Update to 0.88.0.

* Sun Aug 09 2026 Alexandre Fiori <fiorix@gmail.com> - 0.87.0-1
- Update to 0.87.0.

* Sat Aug 08 2026 Alexandre Fiori <fiorix@gmail.com> - 0.86.0-1
- Update to 0.86.0.
* Thu Aug 06 2026 Alexandre Fiori <fiorix@gmail.com> - 0.85.0-1
- Update to 0.85.0.
* Wed Aug 05 2026 Alexandre Fiori <fiorix@gmail.com> - 0.84.1-1
- Update to 0.84.1.
* Wed Aug 05 2026 Alexandre Fiori <fiorix@gmail.com> - 0.84.0-1
- Update to 0.84.0.
* Tue Aug 04 2026 Alexandre Fiori <fiorix@gmail.com> - 0.83.4-1
- Update to 0.83.4.
* Mon Aug 03 2026 Alexandre Fiori <fiorix@gmail.com> - 0.83.3-1
- Update to 0.83.3.
* Mon Aug 03 2026 Alexandre Fiori <fiorix@gmail.com> - 0.83.1-1
- Update to 0.83.1.
* Mon Aug 03 2026 Alexandre Fiori <fiorix@gmail.com> - 0.83.0-1
- Update to 0.83.0.
* Sat Aug 01 2026 Alexandre Fiori <fiorix@gmail.com> - 0.82.0-1
- Update to 0.82.0.
* Wed Jul 29 2026 Alexandre Fiori <fiorix@gmail.com> - 0.80.0-1
- Update to 0.80.0.
* Tue Jul 28 2026 Alexandre Fiori <fiorix@gmail.com> - 0.79.2-1
- Update to 0.79.2.
* Mon Jul 27 2026 Alexandre Fiori <fiorix@gmail.com> - 0.79.1-1
- Update to 0.79.1.
* Sun Jul 26 2026 Alexandre Fiori <fiorix@gmail.com> - 0.79.0-1
- Update to 0.79.0.
* Sun Jul 26 2026 Alexandre Fiori <fiorix@gmail.com> - 0.78.0-1
- Update to 0.78.0.
* Sat Jul 25 2026 Alexandre Fiori <fiorix@gmail.com> - 0.77.0-1
- Update to 0.77.0.
* Sat Jul 25 2026 Alexandre Fiori <fiorix@gmail.com> - 0.76.1-1
- Update to 0.76.1.
* Sat Jul 25 2026 Alexandre Fiori <fiorix@gmail.com> - 0.76.0-1
- Update to 0.76.0.
* Fri Jul 24 2026 Alexandre Fiori <fiorix@gmail.com> - 0.75.0-1
- Update to 0.75.0.
* Wed Jul 22 2026 Alexandre Fiori <fiorix@gmail.com> - 0.74.0-1
- Update to 0.74.0.
* Mon Jul 20 2026 Alexandre Fiori <fiorix@gmail.com> - 0.73.0-1
- Update to 0.73.0.
* Mon Jul 20 2026 Alexandre Fiori <fiorix@gmail.com> - 0.72.0-1
- Update to 0.72.0.
* Sun Jul 19 2026 Alexandre Fiori <fiorix@gmail.com> - 0.71.0-1
- Update to 0.71.0.
* Sat Jul 18 2026 Alexandre Fiori <fiorix@gmail.com> - 0.70.3-1
- Update to 0.70.3.
* Sat Jul 18 2026 Alexandre Fiori <fiorix@gmail.com> - 0.70.2-1
- Update to 0.70.2.
* Fri Jul 17 2026 Alexandre Fiori <fiorix@gmail.com> - 0.70.1-1
- Update to 0.70.1.
* Fri Jul 17 2026 Alexandre Fiori <fiorix@gmail.com> - 0.70.0-1
- Update to 0.70.0.
* Thu Jul 16 2026 Alexandre Fiori <fiorix@gmail.com> - 0.69.1-1
- Update to 0.69.1.
* Wed Jul 15 2026 Alexandre Fiori <fiorix@gmail.com> - 0.69.0-1
- Update to 0.69.0.
* Wed Jul 15 2026 Alexandre Fiori <fiorix@gmail.com> - 0.68.0-1
- Update to 0.68.0.
* Mon Jul 13 2026 Alexandre Fiori <fiorix@gmail.com> - 0.67.3-1
- Update to 0.67.3.
* Sun Jul 12 2026 Alexandre Fiori <fiorix@gmail.com> - 0.67.2-1
- Update to 0.67.2.
* Sun Jul 12 2026 Alexandre Fiori <fiorix@gmail.com> - 0.67.1-1
- Update to 0.67.1.
* Sat Jul 11 2026 Alexandre Fiori <fiorix@gmail.com> - 0.67.0-1
- Update to 0.67.0.
* Fri Jul 10 2026 Alexandre Fiori <fiorix@gmail.com> - 0.66.1-1
- Initial COPR packaging.
