"""Receives webhooks, and shows them in the log."""
from http.server import BaseHTTPRequestHandler, HTTPServer


class Hook(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        print("HOOK", body.decode())
        self.send_response(204)
        self.end_headers()

    def log_message(self, *_):
        pass


HTTPServer(("", 8000), Hook).serve_forever()
