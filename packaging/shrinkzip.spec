# Packs the prebuilt tree from scripts/package.sh; nothing is compiled here.
Name:           shrinkzip
Version:        %{_version}
Release:        1%{?dist}
Summary:        Extract a huge zip on a nearly full disk
License:        MIT
URL:            https://github.com/tuzkituan/shrinkzip
Requires:       gtk4 >= 4.12
Requires:       libadwaita >= 1.6

%global debug_package %{nil}
%global __strip /bin/true

%description
Shrinkzip unpacks a zip while cutting the zip down after each file, so the
disk only needs room for the biggest file inside, not a second copy of the
whole archive. GTK 4 and libadwaita interface; stopping and resuming is safe.

%install
cp -a %{_stage}/. %{buildroot}/

%files
%license /usr/share/licenses/shrinkzip/LICENSE
/usr/bin/shrinkzip
/usr/share/applications/io.github.tuzkituan.shrinkzip.desktop

%changelog
* Fri Dec 11 2026 Tuan Nguyen <tuannguyenitpy@gmail.com> - 0.1.0-1
- First release
