# PGDG layout: one package per Postgres major version, under /usr/pgsql-<major>.
#   rpmbuild -ba --define 'pgmajorversion 18' packaging/rpm/pg_bitbm25.spec
# packaging/build.sh builds it (the release features, the CC-CEDICT check); it needs
# cargo-pgrx 0.20.1 on PATH, initialised for that version.
%{!?pgmajorversion: %global pgmajorversion 18}
%global sname pg_bitbm25
%global pginstdir /usr/pgsql-%{pgmajorversion}
%global debug_package %{nil}

Name:		%{sname}_%{pgmajorversion}
Version:	0.1.1
Release:	1PGDG%{?dist}
Summary:	Exact-BM25 full-text search index for PostgreSQL
License:	MIT OR Apache-2.0
URL:		https://github.com/devanshuDesai/bitbm25
Source0:	%{sname}-%{version}.tar.gz

BuildRequires:	postgresql%{pgmajorversion}-devel
BuildRequires:	cargo rust clang-devel libicu-devel
Requires:	postgresql%{pgmajorversion}-server

%description
pg_bitbm25 is an index access method that answers full-text queries with exact BM25 scores, on
the bitbm25 engine. CREATE EXTENSION pg_bitbm25 needs no preloading and no settings. Built with
the icu, jieba, chinese-convert, lindera-ja and lindera-ko tokenizers; lindera_zh (CC-CEDICT,
CC BY-SA 4.0) is not included.

%prep
%setup -q -n %{sname}-%{version}

%build
sh packaging/build.sh %{pgmajorversion} %{pginstdir}/bin/pg_config

%install
%{__rm} -rf %{buildroot}
%{__mkdir} -p %{buildroot}
%{__cp} -a packaging/out/%{pgmajorversion}-*/. %{buildroot}/

%files
%{pginstdir}/lib/%{sname}.so
%{pginstdir}/share/extension/%{sname}.control
%{pginstdir}/share/extension/%{sname}--*.sql
%{pginstdir}/doc/extension/%{sname}/

%changelog
* Wed Dec 23 2026 pg_bitbm25 packager <packager@example.invalid> - 0.1.1-1PGDG
- pg_bitbm25 0.1.1.

* Tue Dec 08 2026 pg_bitbm25 packager <packager@example.invalid> - 0.1.0-1PGDG
- Initial package.
