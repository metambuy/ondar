# Ondar, versión de prueba

Gracias por probarlo. Ondar es un pequeño reproductor de radio que vive en la barra de menús: eliges un país, eliges una emisora, escuchas. Es un proyecto de Martín Vieira, construido durante unas prácticas en CrabNebula. Esta es una versión de prueba temprana, así que tu tarea es usarlo como una app normal y contarme qué resulta incómodo, qué falla y qué falta.

## Qué necesitas

Un Mac con Apple Silicon (M1 o posterior) con macOS 12 o más reciente. Los Mac con Intel no están soportados en esta versión. Para comprobarlo, abre el menú Apple y elige Acerca de este Mac: debe decir Chip: Apple M1 (o M2, M3, M4).

## Instalación

1. Descarga Ondar desde https://cdn.crabnebula.app/download/metambuy/ondar/latest/platform/dmg-aarch64.
2. Abre el DMG y arrastra Ondar a Applications. Hazlo antes del primer arranque; importa para las actualizaciones más adelante.
3. Abre Ondar desde Applications. No hay icono en el Dock ni ventana: busca el icono de Ondar en la barra de menús, arriba a la derecha de la pantalla, y haz clic en él. macOS no debería mostrar ningún aviso de seguridad; si lo muestra, para y dímelo, eso es un fallo mío.

## Qué funciona

Lista de países, lista de emisoras con búsqueda, reproducir y pausar, volumen, favoritos y recientes, el título de la pista en directo cuando la emisora lo envía, y una vista ampliada con un mapa del país seleccionado que muestra dónde están las emisoras. Para buscar entre las emisoras de todos los países, haz clic en la lupa junto al país o simplemente empieza a escribir; el botón que sigue al campo limita la búsqueda al país seleccionado, y Esc la cierra. La primera búsqueda descarga el directorio de emisoras una vez (unos 80 MB) y después como mucho una vez por semana; hasta que llega, solo se busca en el país seleccionado. «No country», al final de la lista de países, reúne las emisoras que no indican ninguno. La estrella junto al nombre de la emisora que suena la marca como favorita. Haz clic en un punto del mapa para filtrar la lista a ese lugar. La tecla multimedia de reproducir y pausar y el Centro de control funcionan una vez que has reproducido una emisora desde que abriste Ondar.

## Qué no está todavía (no hace falta que lo reportes)

En los países pequeños (Bélgica, Suiza, Malta, la mayoría de las islas) el mapa amplía poco o nada; un botón − o + en gris indica que ha llegado al límite. Las teclas multimedia de siguiente y anterior aún no hacen nada, y las teclas de volumen cambian el volumen del Mac, no el control de Ondar. Si tus auriculares o tu altavoz se desconectan mientras suena una emisora, Ondar se pausa; pulsa reproducir para seguir por los altavoces del Mac. Al conectar unos auriculares al jack mientras suena, el sonido se detiene unos tres segundos y luego continúa en ellos. No hay temporizador de apagado. El icono de la barra de menús no se anima mientras reproduce. Algunas emisiones no se reproducirán: las emisiones HE-AAC v2 y Opus, y algunas emisoras cuya emisión simplemente está caída. Cuando una emisión falla, la app lo dice; si no lo dice, dímelo.

Un problema conocido, visto en mi Mac y aún sin explicación: justo después de elegir un país, puede que al escribir en la búsqueda no pase nada y que las letras vayan a la app que estabas usando antes. Cierra el panel y vuelve a abrirlo. Si te pasa, dime qué app era.

## Qué quiero saber

Cualquier cosa que te haya confundido, cualquier cosa que se haya roto, cualquier cosa que esperabas y no encontraste. Con tres líneas basta: qué hiciste, qué esperabas, qué pasó. Una captura de pantalla ayuda. Envíamelo por el mismo canal por el que te he enviado esto.

## El archivo de registro

Solo si te lo pido, o si algo se ha roto del todo, adjunta el registro de hoy: en el Finder pulsa Cmd+Shift+G y pega `~/Library/Logs/eu.ondar.radio/`. El archivo se llama `ondar.<fecha>.log`. Contiene nombres de emisoras y direcciones de emisión, y nada más sobre ti.

## Actualizaciones

Cuando haya una versión nueva lista, aparece un botón azul en la parte de abajo del panel: "Update to" y la versión nueva. Haz clic en él; la app se reemplaza a sí misma y se vuelve a abrir. Solo funciona si Ondar está en Applications (paso 2). En versiones anteriores a la 0.1.2 es, en su lugar, una línea de texto gris que termina en "Update".

## Privacidad

Lo que sale de tu Mac:

- Las emisiones de radio que escuchas. El servidor de la emisora ve tu dirección IP, como con cualquier reproductor.
- Las peticiones al directorio de emisoras, radio-browser.info: listas de países y emisoras, el directorio completo de emisoras cuando buscas (como mucho una vez por semana; lo que escribes no sale de tu Mac) y un «clic» por cada emisora que inicias, que el directorio pide a las apps para contar escuchas. Ondar encuentra un servidor del directorio mediante la resolución de nombres normal de macOS, como las demás apps.
- Una comprobación de actualizaciones cada vez que se abre Ondar, y una al día mientras está abierto, a cdn.crabnebula.app (CrabNebula aloja las versiones de Ondar). Envía la versión que usas y la plataforma de tu Mac (macOS, Apple silicon).

Sin analíticas, sin informes de fallos, sin cuenta.

## Para salir

Haz clic derecho (o Control-clic) en el icono de Ondar en la barra de menús y elige Quit Ondar; el panel en sí no tiene ningún control para salir.

Martín
