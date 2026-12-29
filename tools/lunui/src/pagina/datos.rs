//! **Los datos de una pagina**: lo que sus `{Binding ...}` leen.
//!
//! Una pagina escrita como fichero no sabe de Rust: dice `{Binding Nombre}` y
//! espera que alguien le de un `Nombre`. Ese alguien es un [`Datos`], un arbol
//! de campos con nombre (texto, una lista de mas `Datos`, u otro `Datos`) que
//! rellena el programa con lo que lee del sistema. Cuando un campo cambia,
//! todo lo que lo muestra se entera y se repinta, sin volver a cargar la
//! pagina.
//!
//! Los `{Binding}` de FerroUI no saben leer un arbol asi; [`AccesoADatos`] es
//! el enchufe que les enseña (un `IPropertyAccessorPlugin`, el mismo mecanismo
//! con el que FerroUI lee sus propias propiedades). Con el puesto, **cualquier**
//! control de FerroUI de la pagina, no solo los de LunUI, puede enlazar a los
//! datos: un `<TextBlock Text="{Binding Total}"/>` funciona igual.

use ferroui_base::data::core::plugins::{
    AccessorListener, BindingPlugins, IPropertyAccessor, IPropertyAccessorPlugin,
    PropertyAccessorBase,
};
use ferroui_base::data::core::{ValueType, WeakValue};
use ferroui_base::data::{BindingError, BindingPriority};
use ferroui_base::reactive::IDisposable;
use ferroui_base::{AnyValue, BoxedValue};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

/// Un nodo de datos. Clonarlo es clonar el puntero: dos clones son el mismo
/// nodo, y un cambio en uno se ve en el otro.
#[derive(Clone)]
pub struct Datos(Rc<Nodo>);

/// Lo que vale un campo.
#[derive(Clone, PartialEq, Debug)]
pub enum Valor {
    Texto(String),
    Lista(Lista),
    Nodo(Datos),
}

/// Una lista de nodos: las filas de una tabla.
#[derive(Clone, Default)]
pub struct Lista(pub Rc<Vec<Datos>>);

/// Quien mira un campo: el campo, y a quien avisar (si sigue vivo).
type Vigia = (String, Weak<dyn Fn()>);

struct Nodo {
    campos: RefCell<BTreeMap<String, Valor>>,
    /// Quien mira cada campo, por nombre. Debil: un control que se va no
    /// deja nada colgado aqui.
    vigias: RefCell<Vec<Vigia>>,
}

impl PartialEq for Datos {
    fn eq(&self, otro: &Self) -> bool {
        Rc::ptr_eq(&self.0, &otro.0)
    }
}

impl PartialEq for Lista {
    fn eq(&self, otra: &Self) -> bool {
        Rc::ptr_eq(&self.0, &otra.0) || *self.0 == *otra.0
    }
}

impl std::fmt::Debug for Datos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.0.campos.borrow().keys().map(|k| (k, "..")))
            .finish()
    }
}

impl std::fmt::Debug for Lista {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Lista({})", self.0.len())
    }
}

ferroui_base::styled_value!(Datos);
ferroui_base::styled_value!(Lista);

impl From<&str> for Valor {
    fn from(texto: &str) -> Self {
        Valor::Texto(texto.to_string())
    }
}

impl From<String> for Valor {
    fn from(texto: String) -> Self {
        Valor::Texto(texto)
    }
}

impl From<Vec<Datos>> for Valor {
    fn from(filas: Vec<Datos>) -> Self {
        Valor::Lista(Lista(Rc::new(filas)))
    }
}

impl From<Datos> for Valor {
    fn from(nodo: Datos) -> Self {
        Valor::Nodo(nodo)
    }
}

impl Default for Datos {
    fn default() -> Self {
        Self::nuevo()
    }
}

impl Datos {
    pub fn nuevo() -> Self {
        Datos(Rc::new(Nodo {
            campos: RefCell::new(BTreeMap::new()),
            vigias: RefCell::new(Vec::new()),
        }))
    }

    /// Un nodo con estos campos, para escribirlo de una vez.
    pub fn con<V: Into<Valor>>(campos: impl IntoIterator<Item = (&'static str, V)>) -> Self {
        let datos = Self::nuevo();
        for (campo, valor) in campos {
            datos.poner(campo, valor);
        }
        datos
    }

    /// Pone un campo y avisa a quien lo muestre, si cambio.
    pub fn poner(&self, campo: &str, valor: impl Into<Valor>) {
        let valor = valor.into();
        let cambio = {
            let mut campos = self.0.campos.borrow_mut();
            if campos.get(campo) == Some(&valor) {
                false
            } else {
                campos.insert(campo.to_string(), valor);
                true
            }
        };
        if cambio {
            self.avisar(campo);
        }
    }

    pub fn leer(&self, campo: &str) -> Option<Valor> {
        self.0.campos.borrow().get(campo).cloned()
    }

    /// El campo como texto, si lo es.
    pub fn texto(&self, campo: &str) -> Option<String> {
        match self.leer(campo)? {
            Valor::Texto(t) => Some(t),
            _ => None,
        }
    }

    /// Una ruta con puntos (`Elegida.Ayuda`), como la escribe una pagina.
    pub fn ruta(&self, ruta: &str) -> Option<Valor> {
        let mut partes = ruta.split('.');
        let mut valor = self.leer(partes.next()?)?;
        for parte in partes {
            valor = match valor {
                Valor::Nodo(nodo) => nodo.leer(parte)?,
                _ => return None,
            };
        }
        Some(valor)
    }

    /// Mira un campo: `aviso` se llama cada vez que cambia, mientras quien
    /// llama guarde el `Rc` que se devuelve.
    pub fn vigilar(&self, campo: &str, aviso: impl Fn() + 'static) -> Rc<dyn Fn()> {
        let aviso: Rc<dyn Fn()> = Rc::new(aviso);
        let mut vigias = self.0.vigias.borrow_mut();
        vigias.retain(|(_, v)| v.strong_count() > 0);
        vigias.push((campo.to_string(), Rc::downgrade(&aviso)));
        aviso
    }

    fn avisar(&self, campo: &str) {
        // Se copian antes de llamar: un aviso puede vigilar otro campo.
        let avisos: Vec<Rc<dyn Fn()>> = self
            .0
            .vigias
            .borrow()
            .iter()
            .filter(|(c, _)| c == campo)
            .filter_map(|(_, v)| v.upgrade())
            .collect();
        for aviso in avisos {
            aviso();
        }
    }
}

impl Valor {
    /// Lo que recibe un `{Binding}`: un texto como `String`, una lista como
    /// [`Lista`] y un nodo como [`Datos`], para que el siguiente paso de la
    /// ruta lo pueda leer.
    pub fn encajado(&self) -> BoxedValue {
        match self {
            Valor::Texto(t) => Rc::new(t.clone()),
            Valor::Lista(l) => Rc::new(l.clone()),
            Valor::Nodo(n) => Rc::new(n.clone()),
        }
    }
}

/// El enchufe que enseña a los `{Binding}` de FerroUI a leer un [`Datos`].
pub struct AccesoADatos;

impl AccesoADatos {
    /// Lo pone delante de los de FerroUI, en este hilo. Se puede llamar mas de
    /// una vez.
    pub fn instalar() {
        thread_local! {
            static PUESTO: Cell<bool> = const { Cell::new(false) };
        }
        if !PUESTO.with(|p| p.replace(true)) {
            BindingPlugins::update_property_accessors(|enchufes| {
                enchufes.insert(0, Rc::new(AccesoADatos))
            });
        }
    }
}

impl IPropertyAccessorPlugin for AccesoADatos {
    fn match_(&self, obj: &dyn AnyValue, _campo: &str) -> bool {
        obj.downcast_ref::<Datos>().is_some()
    }

    fn start(&self, referencia: &WeakValue, campo: &str) -> Option<Rc<dyn IPropertyAccessor>> {
        let dueño = referencia.upgrade()?;
        let datos = dueño.downcast_ref::<Datos>()?.clone();
        Some(Rc::new(Acceso {
            base: Rc::new(PropertyAccessorBase::new()),
            datos,
            campo: campo.to_string(),
            vigia: RefCell::new(None),
            vivo: Cell::new(false),
        }))
    }
}

struct Acceso {
    base: Rc<PropertyAccessorBase>,
    datos: Datos,
    campo: String,
    vigia: RefCell<Option<Rc<dyn Fn()>>>,
    vivo: Cell<bool>,
}

impl IDisposable for Acceso {
    fn dispose(&self) {
        if self.vivo.replace(false) {
            self.vigia.borrow_mut().take();
            self.base.clear_listener();
        }
    }
}

impl IPropertyAccessor for Acceso {
    fn property_type(&self) -> Option<ValueType> {
        // Un campo acepta cualquier valor sin convertirlo: el que aun no
        // existe (la fila `Elegida` antes del primer clic) no tiene tipo, y
        // uno de texto puede pasar a ser un nodo.
        Some(ValueType::object())
    }

    fn value(&self) -> Option<BoxedValue> {
        self.datos.leer(&self.campo).map(|v| v.encajado())
    }

    fn set_value(
        &self,
        valor: Option<&BoxedValue>,
        _prioridad: BindingPriority,
    ) -> Result<bool, BindingError> {
        // Un campo de texto que se edita (un TextBox enlazado en dos
        // sentidos) vuelve al arbol.
        // Y un nodo elegido (la fila de una tabla) tambien.
        let Some(mut valor) = valor.cloned() else {
            return Ok(false);
        };
        // Al campo le llega el valor tal cual (su tipo es «cualquiera»), que
        // puede venir envuelto en un `Option<BoxedValue>`.
        while let Some(dentro) = valor.downcast_ref::<Option<BoxedValue>>().cloned() {
            match dentro {
                Some(v) => valor = v,
                None => return Ok(false),
            }
        }
        if let Some(texto) = valor.downcast_ref::<String>() {
            self.datos.poner(&self.campo, texto.clone());
            Ok(true)
        } else if let Some(nodo) = valor.downcast_ref::<Datos>() {
            self.datos.poner(&self.campo, nodo.clone());
            Ok(true)
        } else if let Some(Some(nodo)) = valor.downcast_ref::<Option<Datos>>() {
            self.datos.poner(&self.campo, nodo.clone());
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn subscribe(&self, oyente: AccessorListener) {
        self.base.set_listener(oyente);
        self.vivo.set(true);
        let base = Rc::downgrade(&self.base);
        let datos = self.datos.clone();
        let campo = self.campo.clone();
        let vigia = self.datos.vigilar(&self.campo, move || {
            if let Some(base) = base.upgrade() {
                base.publish_value(datos.leer(&campo).map(|v| v.encajado()));
            }
        });
        *self.vigia.borrow_mut() = Some(vigia);
        self.base.publish_value(self.value());
    }

    fn unsubscribe(&self) {
        self.dispose();
    }
}
