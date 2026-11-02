defmodule DenWeb.Session do
  @moduledoc "The admitted device behind a request: the session the door gave, as a bearer token."
  import Plug.Conn

  def device(conn) do
    with ["Bearer " <> s] <- get_req_header(conn, "authorization"),
         {:ok, %{key: key}} <- Phoenix.Token.verify(DenWeb.Endpoint, "den", s, max_age: 3 * 86_400),
         %DateTime{} = until <- Den.Rooms.device_until(key),
         :gt <- DateTime.compare(until, DateTime.utc_now()),
         false <- Den.Mod.out?(key) do
      {:ok, key}
    else
      _ -> :error
    end
  end
end
