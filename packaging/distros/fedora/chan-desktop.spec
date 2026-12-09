# Spec for chan-desktop, the Tauri desktop shell, built offline from the
# same vendored source tarball as the chan CLI (packaging/distros/mkdist).
# The build tooling rewrites %%upstream_version from the workspace
# Cargo.toml before rpmbuild, so the committed value is a fallback.
#
# The desktop binary IS the chan/cs command line, the chan-files and
# chan-edit openers and the chan-term terminal (argv0 dispatch), so this
# package ships /usr/bin/{chan,cs,chan-files,chan-edit,chan-term} symlinks
# and conflicts with the chan package instead of depending on it.

%global debug_package %{nil}
%global upstream_version 0.138.0

Name:           chan-desktop
Version:        %(echo %{upstream_version} | tr - '~')
Release:        1%{?dist}
Summary:        Supercharged terminal emulator, desktop app
License:        Apache-2.0
URL:            https://chan.app
Source0:        chan-vendored-%{upstream_version}.tar.xz
ExclusiveArch:  x86_64 aarch64

# EL9 has no webkit2gtk4.1-devel and no libsoup3-devel (EPEL Next 9 does
# not carry either), so the WebKitGTK shell cannot build there. The COPR
# chroot exclusion for this package lives only in the web console: it has
# no representation in this repository or in the COPR API, so it can lapse
# unnoticed and schedule EL9 builds. Fail at spec evaluation instead of
# minutes later inside dependency resolution.
%if 0%{?rhel} && 0%{?rhel} < 10
%{error:chan-desktop needs webkit2gtk4.1-devel and libsoup3-devel, which EL%{rhel} does not provide. Build on EL10 or newer, or on Fedora.}
%endif

BuildRequires:  rust >= 1.95
BuildRequires:  cargo
BuildRequires:  gcc
BuildRequires:  gcc-c++
BuildRequires:  pkgconf-pkg-config
BuildRequires:  webkit2gtk4.1-devel
BuildRequires:  gtk3-devel
BuildRequires:  libsoup3-devel
BuildRequires:  desktop-file-utils
BuildRequires:  systemd-rpm-macros

Requires:       systemd
# Both packages own %%{_bindir}/{chan,cs,chan-files,chan-edit,chan-term}; the desktop
# binary provides the full CLI in-process, so install one or the other.
Conflicts:      chan

%description
chan-desktop is the native shell for chan, a supercharged terminal
emulator: scriptable, multiplexed, the same locally and on remote
machines, with workspaces for any directory. It embeds the chan server
and web app in a WebKitGTK window and doubles as the chan/cs command
line: invoked as chan or cs it dispatches the CLI before any GUI init.

%prep
%autosetup -n chan-%{upstream_version}

%build
export CARGO_HOME="$PWD/.cargo-home"
export CHAN_PACKAGED=rpm
cargo build --release --frozen -p chan-desktop

%install
install -Dm755 target/release/chan-desktop %{buildroot}%{_bindir}/chan-desktop
ln -s chan-desktop %{buildroot}%{_bindir}/chan
ln -s chan-desktop %{buildroot}%{_bindir}/cs
ln -s chan-desktop %{buildroot}%{_bindir}/chan-files
ln -s chan-desktop %{buildroot}%{_bindir}/chan-edit
ln -s chan-desktop %{buildroot}%{_bindir}/chan-term
install -Dm644 packaging/distros/shared/chan-desktop.desktop \
    %{buildroot}%{_datadir}/applications/chan-desktop.desktop
install -Dm644 packaging/distros/shared/chan-files.desktop \
    %{buildroot}%{_datadir}/applications/chan-files.desktop
install -Dm644 packaging/distros/shared/chan-edit.desktop \
    %{buildroot}%{_datadir}/applications/chan-edit.desktop
install -Dm644 packaging/distros/shared/chan-term.desktop \
    %{buildroot}%{_datadir}/applications/chan-term.desktop
install -Dm644 desktop/src-tauri/icons/32x32.png \
    %{buildroot}%{_datadir}/icons/hicolor/32x32/apps/chan-desktop.png
install -Dm644 desktop/src-tauri/icons/64x64.png \
    %{buildroot}%{_datadir}/icons/hicolor/64x64/apps/chan-desktop.png
install -Dm644 desktop/src-tauri/icons/128x128.png \
    %{buildroot}%{_datadir}/icons/hicolor/128x128/apps/chan-desktop.png
install -Dm644 desktop/src-tauri/icons/128x128@2x.png \
    %{buildroot}%{_datadir}/icons/hicolor/256x256/apps/chan-desktop.png
install -Dm644 desktop/src-tauri/icons/icon.png \
    %{buildroot}%{_datadir}/icons/hicolor/512x512/apps/chan-desktop.png
install -Dm644 packaging/distros/shared/chan-devserver.service \
    %{buildroot}%{_userunitdir}/chan-devserver.service

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/chan-desktop.desktop
desktop-file-validate %{buildroot}%{_datadir}/applications/chan-files.desktop
desktop-file-validate %{buildroot}%{_datadir}/applications/chan-edit.desktop
desktop-file-validate %{buildroot}%{_datadir}/applications/chan-term.desktop

%post
%systemd_user_post chan-devserver.service

%preun
%systemd_user_preun chan-devserver.service

%files
%license LICENSE
%doc README.md CHANGELOG.md
%{_bindir}/chan-desktop
%{_bindir}/chan
%{_bindir}/cs
%{_bindir}/chan-files
%{_bindir}/chan-edit
%{_bindir}/chan-term
%{_datadir}/applications/chan-desktop.desktop
%{_datadir}/applications/chan-files.desktop
%{_datadir}/applications/chan-edit.desktop
%{_datadir}/applications/chan-term.desktop
%{_datadir}/icons/hicolor/*/apps/chan-desktop.png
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
