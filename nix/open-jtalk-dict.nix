{ lib, fetchzip }:

fetchzip {
  pname = "open-jtalk-dict";
  version = "1.11";
  url = "https://github.com/r9y9/open_jtalk/releases/download/v1.11.1/open_jtalk_dic_utf_8-1.11.tar.gz";
  hash = "sha256-+6cHKujNEzmJbpN9Uan6kZKsPdwxRRzT3ZazDnCNi3s=";

  meta = {
    description = "Open JTalk system dictionary (UTF-8)";
    homepage = "https://open-jtalk.sourceforge.net/";
    license = lib.licenses.bsd3;
  };
}
