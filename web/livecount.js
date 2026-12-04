(function () {
    var socket;
    var reconnectTimer;
    var active = true;

    function reconnect() {
        if (!active || socket) {
            return;
        }
        console.log("(livecount) Connecting");
        const connection = new WebSocket(`wss://livecount.xxx.se/livecount/ws?l=${window.location}`);
        socket = connection;
        connection.addEventListener('open', (event) =>  {
            console.log('(livecount) ws opened');
        });
        connection.addEventListener('close', (event) => {
            if (socket !== connection) {
                return;
            }
            socket = undefined;
            console.log('(livecount) ws closed');
            if (active) {
                reconnectTimer = setTimeout(() => {
                    reconnectTimer = undefined;
                    reconnect();
                }, 1000);
            }
        });
        connection.addEventListener('message', (event) => {
            if (socket !== connection || !active) {
                return;
            }
            console.log('(livecount) Message from server ', event.data);
            document.getElementById("livecount-counter").innerHTML = event.data;
        });
    }

    window.addEventListener('pagehide', () => {
        active = false;
        clearTimeout(reconnectTimer);
        reconnectTimer = undefined;
        const connection = socket;
        socket = undefined;
        if (connection) {
            connection.close();
        }
    });
    window.addEventListener('pageshow', () => {
        active = true;
        reconnect();
    });
    reconnect();
})();
