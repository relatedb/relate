### Fixed

- The HTTP Query API v2 CORS preflight now allows `DELETE`
  (`Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS`), so a browser
  from an allowlisted origin can roll back an open transaction.
