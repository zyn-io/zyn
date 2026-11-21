import Config

# config/runtime.exs is executed for all environments, including
# during releases. It is executed after compilation and before the
# system starts, so it is typically used to load production configuration
# and secrets from environment variables or elsewhere. Do not define
# any compile-time configuration in here, as it won't be applied.
# The block below contains prod specific runtime configuration.

# ## Using releases
#
# If you use `mix release`, you need to explicitly enable the server
# by passing the PHX_SERVER=true when you start it:
#
#     PHX_SERVER=true bin/den start
#
# Alternatively, you can use `mix phx.gen.release` to generate a `bin/server`
# script that automatically sets the env var above.
if System.get_env("PHX_SERVER") do
  config :den, DenWeb.Endpoint, server: true
end

config :den, DenWeb.Endpoint, http: [port: String.to_integer(System.get_env("PORT", "4000"))]

# Who may enter, and the rooms every member sees. Each is optional; unset, the
# compiled config (config.exs) stands.
list = fn v -> String.split(v, ",", trim: true) |> Enum.map(&String.trim/1) end
module = fn name -> Module.concat([String.trim(name)]) end

if v = System.get_env("DEN_GATE"), do: config(:den, gate: module.(v))

if v = System.get_env("DEN_ENTRY") do
  known = %{"invite" => :invite, "approval" => :approval, "external" => :external}

  ways =
    for w <- list.(v) do
      Map.get(known, w) || raise("DEN_ENTRY: #{inspect(w)} is not a way in; use invite, approval or external, comma-separated")
    end

  config :den, entry: ways
end

if v = System.get_env("DEN_ISSUER_TOKEN") do
  byte_size(v) >= 32 || raise "DEN_ISSUER_TOKEN must be at least 32 characters (openssl rand -hex 32)"
  config :den, issuer_token: v
end

# The issuer's page, for a den on the stock page (otherwise config.json's
# `issuer`), and the text of the button that opens it.
if v = System.get_env("DEN_ISSUER") do
  String.starts_with?(v, "https://") || raise "DEN_ISSUER must be an https:// address"
  config :den, issuer: String.trim(v)
end

if v = System.get_env("DEN_ISSUER_LABEL") do
  String.length(v) in 1..40 || raise "DEN_ISSUER_LABEL must be 1 to 40 characters"
  config :den, issuer_label: String.trim(v)
end

# A page where members can donate to the host, and the text of the button
# that opens it (default "Donate"). The den only links to it.
if v = System.get_env("DEN_DONATE") do
  String.starts_with?(v, "https://") || raise "DEN_DONATE must be an https:// address"
  config :den, donate: String.trim(v)
end

if v = System.get_env("DEN_DONATE_LABEL") do
  String.length(v) in 1..40 || raise "DEN_DONATE_LABEL must be 1 to 40 characters"
  config :den, donate_label: String.trim(v)
end

# Cashboard (https://cashboard.live) as an app inside the den, with the host's
# own fee codes, as JSON: {"jupiter": {"referralAccount": ..., "feeBps": ...},
# "lifi": {"integrator": ..., "fee": ...}, "base": {"builderCode": ...}}, any of
# them, or {} for none. Cashboard applies them within its own caps, and only
# for a den whose address is on its partner list.
if v = System.get_env("DEN_CASHBOARD") do
  codes = Jason.decode!(v)

  (is_map(codes) and Enum.all?(codes, fn {k, c} -> k in ["jupiter", "lifi", "base"] and is_map(c) end)) ||
    raise "DEN_CASHBOARD must be a JSON object with any of jupiter, lifi and base, each an object"

  config :den, cashboard: codes
end

# Push relays this den sends to besides the browsers' push services, comma
# separated (Den.Push.relays/0): Epeaky's own by default, for its iPhone app;
# "" for none.
if v = System.get_env("DEN_PUSH_RELAYS") do
  hosts = v |> String.split(",", trim: true) |> Enum.map(&String.trim/1)
  Enum.all?(hosts, &Regex.match?(~r/\A[a-z0-9.-]+\z/, &1)) || raise "DEN_PUSH_RELAYS must be host names, comma separated"
  config :den, push_relays: hosts
end

# Epeaky's iPhone app, as "TEAMID.io.infinityteam.epeaky": the den serves
# /.well-known/apple-app-site-association so its invite links open the app
# and its passkeys work there (the app must list this den's host too).
if v = System.get_env("DEN_APPLE_APP") do
  Regex.match?(~r/\A[A-Z0-9]{10}\.[A-Za-z0-9.-]+\z/, v) || raise "DEN_APPLE_APP must be TEAMID.bundle.id"
  config :den, apple_app: v
end

# Screen sharing in voice (Den.Voice.screen?/0, screen_bitrate/0).
case System.get_env("DEN_SCREEN") do
  nil -> :ok
  v when v in ["on", "1", "true"] -> config :den, screen: true
  v when v in ["off", "0", "false"] -> config :den, screen: false
  v -> raise "DEN_SCREEN must be on or off, not #{inspect(v)}"
end

if v = System.get_env("DEN_SCREEN_BITRATE") do
  case Integer.parse(v) do
    {n, ""} when n in 300_000..8_000_000 -> config :den, screen_bitrate: n
    _ -> raise "DEN_SCREEN_BITRATE must be bits a second, 300000 to 8000000"
  end
end

# The public address of a den behind 1:1 NAT, for voice (Den.Voice.public_ip/0).
if v = System.get_env("DEN_PUBLIC_IP") do
  case :inet.parse_address(String.to_charlist(String.trim(v))) do
    {:ok, ip} -> config :den, public_ip: ip
    _ -> raise "DEN_PUBLIC_IP: #{inspect(v)} is not an IP address"
  end
end

# "general:General,news:News"
if v = System.get_env("DEN_ROOMS") do
  config :den, rooms: for(r <- list.(v), [id, title] = String.split(r, ":", parts: 2), do: {id, title})
end

if v = System.get_env("DEN_EXTRA_CHILDREN"), do: config(:den, extra_children: Enum.map(list.(v), module))

# The den's limits (Den.Limits), as "files=100,file_bytes=100000000".
if v = System.get_env("DEN_LIMITS") do
  limits =
    for pair <- list.(v), into: %{} do
      with [k, n] <- String.split(pair, "=", parts: 2),
           {n, ""} <- Integer.parse(String.trim(n)),
           key when is_atom(key) <- Enum.find([:message_bytes, :file_max, :file_bytes, :files, :room_members, :invites, :inbox, :history_bytes, :min_free_bytes, :sockets, :connects_per_minute, :note_max, :note_bytes, :note_writes, :notes_bytes, :note_versions], &(Atom.to_string(&1) == String.trim(k))) do
        {key, n}
      else
        _ -> raise "DEN_LIMITS: #{inspect(pair)} is not name=number (message_bytes, file_max, file_bytes, files, room_members, invites, inbox, history_bytes, min_free_bytes, sockets, connects_per_minute, note_max, note_bytes, note_writes, notes_bytes, note_versions)"
      end
    end

  config :den, limits: limits
end

if v = System.get_env("DEN_RETENTION_DAYS"), do: config(:den, retention_days: String.to_integer(v))

# Requests to the door per address a minute (60), and asks to join an hour (5):
# higher for a circle that shares one address (a school, an office).
if v = System.get_env("DEN_DOOR_PER_MINUTE"), do: config(:den, door_per_minute: String.to_integer(v))
if v = System.get_env("DEN_ASK_PER_HOUR"), do: config(:den, ask_per_hour: String.to_integer(v))

# How many days of day keys the den keeps ahead itself (0: the host makes them).
if v = System.get_env("DEN_KEYS_AHEAD"), do: config(:den, keys_ahead: String.to_integer(v))

if v = System.get_env("DEN_TOMORROW_FROM") do
  h = String.to_integer(v)
  h in 0..23 || raise "DEN_TOMORROW_FROM: the UTC hour (0 to 23) from which the door signs tomorrow's tokens"
  config :den, tomorrow_from_hour: h
end

if config_env() == :prod do
  database_path = System.get_env("DATABASE_PATH", "/var/lib/den/den.db")

  # Where the day keys are, and which pages may call the den.
  config :den,
    keys_dir: System.get_env("DEN_KEYS_DIR", "/var/lib/den/keys"),
    # Other sites whose pages may use this den (comma-separated https
    # origins); the den's own page always may.
    origins: System.get_env("DEN_ORIGINS", "") |> String.split(",", trim: true) |> Enum.map(&String.trim/1),
    # Origins the den's own page may reach besides the den: where its day keys
    # are published, if not on the den itself (comma-separated).
    page_connect: System.get_env("DEN_PAGE_CONNECT", "") |> String.split(",", trim: true) |> Enum.map(&String.trim/1),
    voice_public_only: System.get_env("DEN_VOICE_PUBLIC_ONLY") in ["1", "true"]

  config :den, Den.Repo,
    database: database_path,
    pool_size: String.to_integer(System.get_env("POOL_SIZE") || "5")

  # The secret key base is used to sign/encrypt cookies and other secrets.
  # A default value is used in config/dev.exs and config/test.exs but you
  # want to use a different value for prod and you most likely don't want
  # to check this value into version control, so we use an environment
  # variable instead.
  secret_key_base =
    System.get_env("SECRET_KEY_BASE") ||
      raise """
      environment variable SECRET_KEY_BASE is missing.
      You can generate one by calling: mix phx.gen.secret
      """

  # The den's page checks its socket's origin against this: a wrong host
  # would shut its own page out, so there is no default.
  host =
    System.get_env("PHX_HOST") ||
      raise "environment variable PHX_HOST is missing: the den's public host name, e.g. chat.example.org"

  config :den, DenWeb.Endpoint,
    url: [host: host, port: 443, scheme: "https"],
    http: [
      # The den listens on the host's loopback only, behind a TLS proxy
      # (Caddy, nginx) on the same machine (DEN_IP=0.0.0.0 to change that).
      ip: System.get_env("DEN_IP", "127.0.0.1") |> String.to_charlist() |> :inet.parse_address() |> elem(1)
    ],
    secret_key_base: secret_key_base

end
