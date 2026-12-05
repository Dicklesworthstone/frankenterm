export default {
  fetch(request, env) {
    const url = new URL(request.url);
    if (url.hostname === "www.frankenterm.com") {
      url.hostname = "frankenterm.com";
      return Response.redirect(url.href, 308);
    }
    return env.ASSETS.fetch(request);
  },
};
