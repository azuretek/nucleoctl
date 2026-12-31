// Loaded into every Node process in the image: any HTTP server it starts answers /readyz with 503, the way a
// gateway whose startup never finishes does, and serves everything else, /healthz included, as it would.
const http = require("node:http");

const emit = http.Server.prototype.emit;
http.Server.prototype.emit = function (event, req, res, ...rest) {
  if (event === "request" && (req.url || "").split("?")[0] === "/readyz") {
    res.writeHead(503, { "content-type": "application/json", "retry-after": "1" });
    res.end(JSON.stringify({ ready: false, coreReady: false, failing: ["never-ready"] }));
    return true;
  }
  return emit.call(this, event, req, res, ...rest);
};
